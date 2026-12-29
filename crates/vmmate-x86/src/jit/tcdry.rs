//! Persistent translated-code cache, increment 0 (x86-emulator.md 10.10): a measurement-only
//! dry run. Nothing is loaded and generated code does not change.
//!
//! `VMMATE_X86_TC_DRY=record:<dir>`: every block translated from a PE image (not rebased, no
//! direct call predicted from a register) is recorded at process exit in `<dir>/<pid>.rec`:
//! its image identity and base, rva, the guest bytes it decoded (instructions and live_in's
//! look-ahead, as runs), the exit/binding digests of the images those bytes lie in, and its
//! translation time.
//!
//! `VMMATE_X86_TC_DRY=check:<dir>`: every block translated is looked up in the records of
//! `<dir>`; for a recorded one the load checks run (bytes equal to memory, digests equal,
//! every decoded page already execute-verified before the translation) and their cost is
//! timed. At exit one report line (`vmmate-x86: tcdry ...`): translations, in images,
//! rebased, recorded, replaceable, the translation time replaceable blocks took against the
//! checks' time, and the share of recorded blocks of the touched 64 KiB groups that ran.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::{AddrMap, Jit, code_avail, exec, xcopy};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct ImageId {
    stamp: u32,
    size: u32,
    checksum: u32,
    base: u64,
}

#[derive(Clone, Copy)]
struct Image {
    id: ImageId,
    end: u64,
    rebased: bool,
}

enum Mode {
    Off,
    Record(String),
    Check(String),
}

static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();

fn mode() -> &'static Mode {
    MODE.get_or_init(|| match std::env::var("VMMATE_X86_TC_DRY") {
        Ok(v) if v.starts_with("record:") => Mode::Record(v[7..].to_string()),
        Ok(v) if v.starts_with("check:") => Mode::Check(v[6..].to_string()),
        _ => Mode::Off,
    })
}

pub(crate) fn on() -> bool {
    !matches!(mode(), Mode::Off)
}

/// One recorded block.
struct Rec {
    /// (rva, bytes) runs of the guest code decoded (rva in its own image)
    runs: Vec<(u64, Vec<u8>)>,
    digests: Vec<(ImageId, u64)>,
    ns: u64,
}

#[derive(Default)]
struct State {
    /// 64 KiB granule -> image containing it (None: none)
    granules: AddrMap<Option<Image>>,
    images: Vec<Image>,
    /// recorded blocks this run (record mode) or loaded from the records (check mode)
    recs: HashMap<(ImageId, u64), Rec>,
    loaded: bool,
    /// check mode: (image, rva) of the recorded blocks translated this run
    ran: std::collections::HashSet<(ImageId, u64)>,
    /// digest of each image's exits and bindings, as of DIGEST_VERSION
    digests: HashMap<ImageId, (u64, u64)>,
    /// blocks not recorded because an image they read is rebased, by image
    rebased: HashMap<ImageId, u64>,
    /// the loader-side index (check mode): per image base, its identity and its blocks sorted
    /// by rva (rva, first run, run count, first digest, digest count)
    lidx: AddrMap<(ImageId, Vec<LEntry>)>,
    /// runs (address, offset into `lbytes`, length; adjacent instructions merged) and the
    /// digests the blocks need
    lruns: Vec<(u64, u32, u32)>,
    lbytes: Vec<u8>,
    ldigs: Vec<(ImageId, u64)>,
    /// image by base, and its digest as of a DIGEST_VERSION
    lbase: AddrMap<Image>,
    ldig: AddrMap<(u64, u64)>,
}

/// A block in the loader-side index: (rva, first run, run count, first digest, digest count).
type LEntry = (u32, u32, u16, u32, u8);

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Bumped by every exit or binding change (the digests are recomputed lazily).
pub(crate) static DIGEST_VERSION: AtomicU64 = AtomicU64::new(1);

static TRANSLATED: AtomicU64 = AtomicU64::new(0);
static IN_IMAGES: AtomicU64 = AtomicU64::new(0);
static REBASED: AtomicU64 = AtomicU64::new(0);
static PRED: AtomicU64 = AtomicU64::new(0);
static RECORDED: AtomicU64 = AtomicU64::new(0);
static FOUND: AtomicU64 = AtomicU64::new(0);
static BYTES_OK: AtomicU64 = AtomicU64::new(0);
static DIGEST_OK: AtomicU64 = AtomicU64::new(0);
static VERIFIED_OK: AtomicU64 = AtomicU64::new(0);
static REPLACEABLE: AtomicU64 = AtomicU64::new(0);
static REPL_NS: AtomicU64 = AtomicU64::new(0);
static ALL_NS: AtomicU64 = AtomicU64::new(0);
static CHECK_NS: AtomicU64 = AtomicU64::new(0);
static LOADER_NS: AtomicU64 = AtomicU64::new(0);
static LOADER_OK: AtomicU64 = AtomicU64::new(0);
static LOADER_OK_REBASED: AtomicU64 = AtomicU64::new(0);
/// Blocks not recorded because the record is full ([`MAX_RECS`]).
static CAPPED: AtomicU64 = AtomicU64::new(0);
const MAX_RECS: usize = 2_000_000;

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

/// The image containing `a`, scanning for a PE header at 64 KiB boundaries below (memoized
/// per granule).
fn image_of(st: &mut State, a: u64) -> Option<Image> {
    let g = a >> 16;
    if let Some(r) = st.granules.get(&g) {
        return r.filter(|im| a < im.end);
    }
    let mut visited = Vec::new();
    let mut found = None;
    let mut base = a & !0xffff;
    for _ in 0..512 {
        if let Some(r) = st.granules.get(&(base >> 16)) {
            found = r.filter(|im| a < im.end);
            break;
        }
        // (an unmapped granule is not remembered: an image may be mapped there later)
        let mapped = code_avail(base) >= 2;
        if mapped {
            visited.push(base >> 16);
        }
        if mapped
            && let Some(mz) = xcopy::read::<64>(base)
            && mz[0] == b'M'
            && mz[1] == b'Z'
        {
            let lfanew = u32_at(&mz, 60) as u64;
            if lfanew < 0x1000
                && code_avail(base + lfanew) >= 15
                && let Some(pe) = xcopy::read::<0x78>(base + lfanew)
                && pe[..4] == *b"PE\0\0"
            {
                let opt = 24;
                let magic = u16::from_le_bytes([pe[opt], pe[opt + 1]]);
                let (image_base, size, checksum) = if magic == 0x20b {
                    (
                        u64::from_le_bytes(pe[opt + 24..opt + 32].try_into().unwrap()),
                        u32_at(&pe, opt + 56),
                        u32_at(&pe, opt + 64),
                    )
                } else {
                    (
                        u32_at(&pe, opt + 28) as u64,
                        u32_at(&pe, opt + 56),
                        u32_at(&pe, opt + 64),
                    )
                };
                let im = Image {
                    id: ImageId {
                        stamp: u32_at(&pe, 8),
                        size,
                        checksum,
                        base,
                    },
                    end: base + size as u64,
                    rebased: image_base != base,
                };
                st.images.push(im);
                // every granule of the image
                for k in (base >> 16)..=((im.end - 1) >> 16) {
                    st.granules.insert(k, Some(im));
                }
                found = (a < im.end).then_some(im);
            }
            break;
        }
        if base < 0x10000 {
            break;
        }
        base -= 0x10000;
    }
    for v in visited {
        st.granules.entry(v).or_insert(None);
    }
    found
}

/// Order-independent digest of the exits and bindings inside `im` (shared with `tc::digest`,
/// including its `VMMATE_X86_TC_STABLEKEY` behaviour).
fn digest(st: &mut State, jit: &Jit, im: &Image) -> u64 {
    let v = DIGEST_VERSION.load(Relaxed);
    if let Some(&(ver, d)) = st.digests.get(&im.id)
        && ver == v
    {
        return d;
    }
    let d = super::tc::digest_range(jit, im.id.base, im.end);
    st.digests.insert(im.id, (v, d));
    d
}

/// A block of `rip` was translated: `reads` are the (address, length) runs its decoding
/// read, `pred` whether a direct call was predicted from a register, `ns` the translation
/// time, `verified_before` whether every page read was execute-verified before it started.
pub(crate) fn on_translate(
    jit: &Jit,
    rip: u64,
    reads: &[(u64, u32)],
    pred: bool,
    ns: u64,
    verified_before: bool,
) {
    let m = mode();
    if matches!(m, Mode::Off) {
        return;
    }
    TRANSLATED.fetch_add(1, Relaxed);
    ALL_NS.fetch_add(ns, Relaxed);
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = g.get_or_insert_with(State::default);
    let Some(im) = image_of(st, rip) else {
        return;
    };
    // every byte read inside an image (its own or others, live_in's look-ahead)
    let mut images = vec![im];
    for &(a, n) in reads {
        match image_of(st, a) {
            Some(i2) if a + n as u64 <= i2.end => {
                if !images.iter().any(|x| x.id == i2.id) {
                    images.push(i2);
                }
            }
            _ => return,
        }
    }
    IN_IMAGES.fetch_add(1, Relaxed);
    // rebased images are recorded too (the key holds the base): whether their base is stable
    // across starts is what the check measures
    let rebased = images.iter().any(|i| i.rebased);
    if rebased {
        REBASED.fetch_add(1, Relaxed);
        for i in images.iter().filter(|i| i.rebased) {
            *st.rebased.entry(i.id).or_insert(0) += 1;
        }
    }
    if pred {
        PRED.fetch_add(1, Relaxed);
        return;
    }
    let key = (im.id, rip - im.id.base);
    match m {
        Mode::Record(_) => {
            let mut runs = Vec::with_capacity(reads.len());
            for &(a, n) in reads {
                let mut b = vec![0u8; n as usize];
                if !xcopy::copy(&mut b, a) {
                    return;
                }
                runs.push((a, b));
            }
            let digests = images.iter().map(|i| (i.id, digest(st, jit, i))).collect();
            if st.recs.len() >= MAX_RECS {
                CAPPED.fetch_add(1, Relaxed);
                return;
            }
            st.recs.insert(key, Rec { runs, digests, ns });
            RECORDED.fetch_add(1, Relaxed);
        }
        Mode::Check(dir) => {
            if !st.loaded {
                st.loaded = true;
                load(st, dir);
            }
            st.ran.insert(key);
            // the loader-side check as increment 1 would do it (index, memcmp, digests,
            // pages), timed on its own
            let t1 = std::time::Instant::now();
            let lok = loader_check(st, jit, rip);
            LOADER_NS.fetch_add(t1.elapsed().as_nanos() as u64, Relaxed);
            if lok {
                LOADER_OK.fetch_add(1, Relaxed);
                if rebased {
                    LOADER_OK_REBASED.fetch_add(1, Relaxed);
                }
            }
            let t0 = std::time::Instant::now();
            let Some(r) = st.recs.get(&key) else {
                return;
            };
            FOUND.fetch_add(1, Relaxed);
            // (as a loader would: no allocation; runs are single instructions)
            let bytes = r.runs.iter().all(|(a, b)| {
                let mut c = [0u8; 16];
                let n = b.len().min(16);
                xcopy::copy(&mut c[..n], *a) && c[..n] == b[..n]
            });
            let n_d = r.digests.len();
            let mut wanted = [(
                ImageId {
                    stamp: 0,
                    size: 0,
                    checksum: 0,
                    base: 0,
                },
                0u64,
            ); 8];
            for (w, d) in wanted.iter_mut().zip(r.digests.iter()) {
                *w = *d;
            }
            let digests = n_d <= 8
                && wanted[..n_d].iter().all(|(id, d)| {
                    // (found by its base: mapped by now if the block's bytes matched)
                    let im = match st.images.iter().find(|i| i.id == *id).copied() {
                        Some(i) => Some(i),
                        None => image_of(st, id.base).filter(|i| i.id == *id),
                    };
                    im.is_some_and(|i| digest(st, jit, &i) == *d)
                });
            CHECK_NS.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
            if bytes {
                BYTES_OK.fetch_add(1, Relaxed);
            }
            if digests {
                DIGEST_OK.fetch_add(1, Relaxed);
            }
            if verified_before {
                VERIFIED_OK.fetch_add(1, Relaxed);
            }
            if bytes && digests && verified_before {
                REPLACEABLE.fetch_add(1, Relaxed);
                REPL_NS.fetch_add(ns, Relaxed);
            }
        }
        Mode::Off => {}
    }
}

/// Check mode, before `rip` is translated: are all pages its recorded block decoded
/// execute-verified now (as a loader would need at the miss)? None: no record (or not
/// checking).
pub(crate) fn verified_before(rip: u64) -> Option<bool> {
    let Mode::Check(dir) = mode() else {
        return None;
    };
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = g.get_or_insert_with(State::default);
    if !st.loaded {
        st.loaded = true;
        load(st, dir);
    }
    let im = image_of(st, rip)?;
    let r = st.recs.get(&(im.id, rip - im.id.base))?;
    Some(
        r.runs
            .iter()
            .all(|(a, b)| exec::verified(*a) && exec::verified(*a + b.len().max(1) as u64 - 1)),
    )
}

/// Build the loader-side index from the parsed records (check mode).
fn build_index(st: &mut State) {
    let mut by: AddrMap<(ImageId, Vec<LEntry>)> = AddrMap::default();
    for ((id, rva), r) in &st.recs {
        let first = st.lruns.len() as u32;
        for (a, b) in &r.runs {
            // consecutive instructions make one run (one copy and compare)
            if st.lruns.len() as u32 > first
                && let Some(last) = st.lruns.last_mut()
                && last.0 + last.2 as u64 == *a
                && last.1 + last.2 == st.lbytes.len() as u32
            {
                last.2 += b.len() as u32;
            } else {
                st.lruns.push((*a, st.lbytes.len() as u32, b.len() as u32));
            }
            st.lbytes.extend_from_slice(b);
        }
        let nruns = st.lruns.len() as u32 - first;
        let fd = st.ldigs.len() as u32;
        for (i, d) in &r.digests {
            st.ldigs.push((*i, *d));
        }
        by.entry(id.base)
            .or_insert_with(|| (*id, Vec::new()))
            .1
            .push((*rva as u32, first, nruns as u16, fd, r.digests.len() as u8));
    }
    for v in by.values_mut() {
        v.1.sort_unstable_by_key(|e| e.0);
    }
    st.lidx = by;
}

/// The loader's check of `rip`'s recorded block: found by image base and rva (binary search),
/// every run equal to memory (one copy and compare per run, no allocation), the digests of the
/// images it read equal to theirs now, its pages verified.
fn loader_check(st: &mut State, jit: &Jit, rip: u64) -> bool {
    let Some(im) = image_of(st, rip) else {
        return false;
    };
    let Some((id, v)) = st.lidx.get(&im.id.base) else {
        return false;
    };
    if *id != im.id {
        return false;
    }
    let rva = (rip - im.id.base) as u32;
    let Ok(k) = v.binary_search_by_key(&rva, |e| e.0) else {
        return false;
    };
    let (_, fr, nr, fd, nd) = v[k];
    let mut last_page = u64::MAX;
    for &(a, off, len) in &st.lruns[fr as usize..fr as usize + nr as usize] {
        // pages verified (each distinct page once)
        for pg in [a >> 12, (a + len.max(1) as u64 - 1) >> 12] {
            if pg != last_page {
                if !exec::verified(pg << 12) {
                    return false;
                }
                last_page = pg;
            }
        }
        // bytes equal, 64 at a time
        let mut c = [0u8; 64];
        let mut done = 0usize;
        while done < len as usize {
            let n = (len as usize - done).min(64);
            let at = off as usize + done;
            if !xcopy::copy(&mut c[..n], a + done as u64) || c[..n] != st.lbytes[at..at + n] {
                return false;
            }
            done += n;
        }
    }
    let ver = DIGEST_VERSION.load(Relaxed);
    for j in fd as usize..fd as usize + nd as usize {
        let (want, d) = st.ldigs[j];
        let base = want.base;
        // the image at that base now must be the one the digest was taken of (an image
        // unloaded and another mapped there is a different identity)
        let cached = st.lbase.get(&base).copied().filter(|i| i.id == want);
        let cur = match st.ldig.get(&base) {
            Some(&(v, cur)) if v == ver && cached.is_some() => cur,
            _ => {
                let i2 = match cached {
                    Some(i) => i,
                    None => match image_of(st, base).filter(|i| i.id == want) {
                        Some(i) => {
                            st.lbase.insert(base, i);
                            i
                        }
                        None => {
                            st.lbase.remove(&base);
                            return false;
                        }
                    },
                };
                let cur = digest(st, jit, &i2);
                st.ldig.insert(base, (ver, cur));
                cur
            }
        };
        if cur != d {
            return false;
        }
    }
    true
}

/// Is every page `reads` touches execute-verified now?
pub(crate) fn verified(reads: &[(u64, u32)]) -> bool {
    reads
        .iter()
        .all(|&(a, n)| exec::verified(a) && exec::verified(a + n.max(1) as u64 - 1))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn id_str(id: &ImageId) -> String {
    format!(
        "{:x}.{:x}.{:x}.{:x}",
        id.stamp, id.size, id.checksum, id.base
    )
}

fn id_parse(s: &str) -> Option<ImageId> {
    let mut it = s.split('.').map(|x| u64::from_str_radix(x, 16).ok());
    Some(ImageId {
        stamp: it.next()?? as u32,
        size: it.next()?? as u32,
        checksum: it.next()?? as u32,
        base: it.next()??,
    })
}

/// Read every record of `dir` (lines: image rva ns digests runs).
fn load(st: &mut State, dir: &str) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let Ok(text) = std::fs::read_to_string(e.path()) else {
            continue;
        };
        for line in text.lines() {
            let f: Vec<&str> = line.split(' ').collect();
            if f.len() < 5 {
                continue;
            }
            let (Some(id), Ok(rva), Ok(ns)) = (
                id_parse(f[0]),
                u64::from_str_radix(f[1], 16),
                f[2].parse::<u64>(),
            ) else {
                continue;
            };
            let digests = f[3]
                .split(',')
                .filter_map(|d| {
                    let (i, v) = d.split_once('=')?;
                    Some((id_parse(i)?, u64::from_str_radix(v, 16).ok()?))
                })
                .collect();
            let runs = f[4..]
                .iter()
                .filter_map(|r| {
                    let (a, b) = r.split_once(':')?;
                    Some((u64::from_str_radix(a, 16).ok()?, unhex(b)?))
                })
                .collect();
            st.recs.insert((id, rva), Rec { runs, digests, ns });
        }
    }
    build_index(st);
}

/// At process exit: write the records (record mode) or print the report (check mode).
pub fn finish() {
    let m = mode();
    if matches!(m, Mode::Off) {
        return;
    }
    // (a thread killed inside on_translate must not hang the exit: give up after 1 s)
    let mut g = None;
    for _ in 0..100 {
        match STATE.try_lock() {
            Ok(x) => {
                g = Some(x);
                break;
            }
            Err(std::sync::TryLockError::Poisoned(e)) => {
                g = Some(e.into_inner());
                break;
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
        }
    }
    let Some(g) = g else {
        eprintln!("vmmate-x86: tcdry: state busy at exit, nothing written");
        return;
    };
    let Some(st) = g.as_ref() else {
        return;
    };
    match m {
        Mode::Record(dir) => {
            let _ = std::fs::create_dir_all(dir);
            let mut out = String::new();
            for ((id, rva), r) in &st.recs {
                let d: Vec<String> = r
                    .digests
                    .iter()
                    .map(|(i, v)| format!("{}={v:x}", id_str(i)))
                    .collect();
                let runs: Vec<String> = r
                    .runs
                    .iter()
                    .map(|(a, b)| format!("{a:x}:{}", hex(b)))
                    .collect();
                out += &format!(
                    "{} {rva:x} {} {} {}\n",
                    id_str(id),
                    r.ns,
                    d.join(","),
                    runs.join(" ")
                );
            }
            let path = format!("{dir}/{}.rec", std::process::id());
            let tmp = format!("{path}.tmp");
            if std::fs::write(&tmp, out).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
            let mut rb: Vec<_> = st.rebased.iter().collect();
            rb.sort_by_key(|e| std::cmp::Reverse(*e.1));
            for (id, n) in rb.iter().take(10) {
                eprintln!(
                    "vmmate-x86: tcdry rebased image {} ({n} blocks)",
                    id_str(id)
                );
            }
            eprintln!(
                "vmmate-x86: tcdry record: translated {} in images {} rebased {} pred {} recorded {} ({} ms){}",
                TRANSLATED.load(Relaxed),
                IN_IMAGES.load(Relaxed),
                REBASED.load(Relaxed),
                PRED.load(Relaxed),
                RECORDED.load(Relaxed),
                ALL_NS.load(Relaxed) / 1_000_000,
                match CAPPED.load(Relaxed) {
                    0 => String::new(),
                    n => format!(" ({n} more not recorded: the record is full)"),
                }
            );
        }
        Mode::Check(_) => {
            // page groups: of the recorded blocks in the 64 KiB groups this run touched, how
            // many ran
            let groups: std::collections::HashSet<(ImageId, u64)> =
                st.ran.iter().map(|(id, rva)| (*id, rva >> 16)).collect();
            let in_groups = st
                .recs
                .keys()
                .filter(|(id, rva)| groups.contains(&(*id, rva >> 16)))
                .count();
            let ran = st.recs.keys().filter(|k| st.ran.contains(k)).count();
            eprintln!(
                "vmmate-x86: tcdry check: translated {} ({} ms) in images {} rebased {} pred {} found {} bytes-ok {} digests-ok {} verified-ok {} replaceable {} ({} ms of translation) checks {} ms; loader check: {} ok ({} of them rebased) in {} ms; groups: {} recorded blocks in touched groups, {} ran",
                TRANSLATED.load(Relaxed),
                ALL_NS.load(Relaxed) / 1_000_000,
                IN_IMAGES.load(Relaxed),
                REBASED.load(Relaxed),
                PRED.load(Relaxed),
                FOUND.load(Relaxed),
                BYTES_OK.load(Relaxed),
                DIGEST_OK.load(Relaxed),
                VERIFIED_OK.load(Relaxed),
                REPLACEABLE.load(Relaxed),
                REPL_NS.load(Relaxed) / 1_000_000,
                CHECK_NS.load(Relaxed) / 1_000_000,
                LOADER_OK.load(Relaxed),
                LOADER_OK_REBASED.load(Relaxed),
                LOADER_NS.load(Relaxed) / 1_000_000,
                in_groups,
                ran
            );
        }
        Mode::Off => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jit::Config;
    use crate::jit::native::{Intrinsic, NativeBind, NativeRet};

    unsafe extern "C" fn fn1(_: *mut crate::CpuState, _: u64, _: u64, _: u64, _: u64) -> NativeRet {
        NativeRet::ret(1, 0)
    }

    unsafe extern "C" fn fn2(_: *mut crate::CpuState, _: u64, _: u64, _: u64, _: u64) -> NativeRet {
        NativeRet::ret(2, 0)
    }

    #[test]
    fn tcdry_digest_follows_tc_stablekey() {
        let id = ImageId {
            stamp: 1,
            size: 0x10000,
            checksum: 0,
            base: 0x1000_0000,
        };
        let im = Image {
            id,
            end: id.base + id.size as u64,
            rebased: false,
        };
        let sid = NativeBind::stable_id_of("provider", "ntdll.dll!RtlTest", 5, 0, false);
        let sid_other = NativeBind::stable_id_of("provider", "ntdll.dll!RtlOther", 5, 0, false);

        let make = |f: Option<crate::jit::native::NativeFn>, stable_id: u64| {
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
        let j_anon1 = make(Some(fn1), 0);
        let j_anon2 = make(Some(fn2), 0);

        assert_eq!(
            digest(&mut State::default(), &j1, &im),
            super::super::tc::digest_range(&j1, im.id.base, im.end)
        );

        #[cfg(feature = "test-hooks")]
        {
            super::super::tc::test_set_stable_key(Some(true));
            let d1 = digest(&mut State::default(), &j1, &im);
            let d2 = digest(&mut State::default(), &j2, &im);
            let d_other = digest(&mut State::default(), &j_other, &im);
            let d_anon1 = digest(&mut State::default(), &j_anon1, &im);
            let d_anon2 = digest(&mut State::default(), &j_anon2, &im);
            assert_eq!(
                d1, d2,
                "STABLEKEY=1 must keep tcdry digest across shifted fn"
            );
            assert_ne!(d1, d_other, "different stable_id must change tcdry digest");
            assert_ne!(
                d_anon1, d_anon2,
                "anonymous binding (stable_id == 0) must still depend on fn offset"
            );

            super::super::tc::test_set_stable_key(Some(false));
            let l1 = digest(&mut State::default(), &j1, &im);
            let l2 = digest(&mut State::default(), &j2, &im);
            assert_ne!(
                l1, l2,
                "STABLEKEY=0 must change tcdry digest across shifted fn"
            );
            super::super::tc::test_set_stable_key(None);
        }
    }
}
