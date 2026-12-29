//! Shader packs: the guest bytecode behind a pipeline manifest's entries, for the pre-launch
//! shader replay (`VMMATE_SHADER_REPLAY=1`, default off; docs/designs/shader-replay.md).
//!
//! The executor appends every shader a recorded manifest entry names to
//! `<VMMATE_PIPELINES>/<pid>-<n>.vpb` (beside the process's `.vpm`). At stop the controller
//! parses those files, keeps the shaders the merged manifest names, in the order the app first
//! used them, as the store's `shaders.vpb` in the environment's own scope (never a shared store:
//! bytecode never crosses environments, and it never leaves the Mac), and hands it back as
//! `replay.vpb` to a replay run in the same environment.
//!
//! A pack is written by a guest-influenced process, so [`parse`] treats it as untrusted: every
//! length and count is bounded before anything is allocated, every record's FNV-1a hash and
//! length must match its bytes (the names the manifest uses, `manifest::ShaderRef`), the stage
//! must be one a manifest names, and nothing follows the last record. A replay of a pack is the
//! same as the guest calling CreateShader with those bytes in its own environment, which it can
//! do anyway; a wrong record costs one wasted translation.
//!
//! Format (little-endian), version [`VERSION`]:
//!
//! ```text
//! magic "VMMSHDR\0", version u32
//! records:   stage u8 (ShaderStage 0..=5), len u32 (1..=MAX_RECORD), hash u64, bytes[len]
//! ```
//!
//! Records are appended, so a process killed during a write leaves a torn last record: a
//! per-process file is read with `torn_ok`, which drops that tail and keeps the records before
//! it; the controller's own files are written whole and read without it.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use crate::cmd::ShaderStage;
use crate::manifest::{Manifest, ShaderRef, bytecode_hash};

/// The first protocol minor whose consumer runs [`crate::cmd::Ext::ShaderReplay`].
pub const MINOR: u16 = 36;

pub const MAGIC: &[u8; 8] = b"VMMSHDR\0";
pub const VERSION: u32 = 1;
/// Bytes before the first record.
pub const HEADER_BYTES: usize = 12;
/// Bytes of a record before its bytecode.
pub const RECORD_HEADER: usize = 13;
/// Largest shader kept (a game's largest DXBC is well under this).
pub const MAX_RECORD: u32 = 4 << 20;
/// Most shaders in one pack (the manifest's pipelines name at most 5 each, computes 1).
pub const MAX_RECORDS: usize = 16384;
/// Largest pack read or written.
pub const MAX_BYTES: usize = 64 << 20;

/// A per-process pack's extension (`<pid>-<n>.vpb`).
pub const EXT: &str = "vpb";
/// The store's pack, beside `pipelines.vpm`.
pub const STORE_FILE: &str = "shaders.vpb";
/// The pack a replay run reads from its `VMMATE_PIPELINES` directory.
pub const REPLAY_FILE: &str = "replay.vpb";
/// Its presence asks a running replay to stop (the controller writes it when a game starts).
pub const STOP_FILE: &str = "replay.stop";
/// The replay's outcome ([`ReplayLine`]), written by the executor when it ends.
pub const OUT_FILE: &str = "replay.out";

/// One shader: its stage and bytecode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shader {
    pub stage: ShaderStage,
    pub bytes: Vec<u8>,
}

impl Shader {
    pub fn sref(&self) -> ShaderRef {
        ShaderRef::of(&self.bytes)
    }
}

/// A parsed pack: shaders in file order, each bytecode once (the first record wins).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pack {
    pub shaders: Vec<Shader>,
    /// Bytes of all bytecode held.
    pub bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackError {
    TooLarge,
    Magic,
    /// Another format version (ignored, not reported loudly).
    Version(u32),
    Truncated,
    Count,
    Field(&'static str),
}

impl core::fmt::Display for PackError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PackError::TooLarge => write!(f, "shader pack larger than {MAX_BYTES} bytes"),
            PackError::Magic => write!(f, "not a shader pack"),
            PackError::Version(v) => write!(f, "shader pack version {v} (want {VERSION})"),
            PackError::Truncated => write!(f, "shader pack truncated"),
            PackError::Count => write!(f, "more than {MAX_RECORDS} shaders"),
            PackError::Field(w) => write!(f, "bad {w}"),
        }
    }
}

/// The wire value of a stage a pack may hold (no mesh-pipeline stages: manifests never name
/// them).
pub fn stage_code(s: ShaderStage) -> Option<u8> {
    match s {
        ShaderStage::Amplification | ShaderStage::Mesh => None,
        s => Some(s as u32 as u8),
    }
}

fn stage_of(c: u8) -> Option<ShaderStage> {
    Some(match c {
        0 => ShaderStage::Vertex,
        1 => ShaderStage::Pixel,
        2 => ShaderStage::Geometry,
        3 => ShaderStage::Hull,
        4 => ShaderStage::Domain,
        5 => ShaderStage::Compute,
        _ => return None,
    })
}

/// A pack's header.
pub fn header() -> [u8; HEADER_BYTES] {
    let mut h = [0u8; HEADER_BYTES];
    h[..8].copy_from_slice(MAGIC);
    h[8..].copy_from_slice(&VERSION.to_le_bytes());
    h
}

/// Appends one record to `out`; false (nothing written) for a stage or length a pack cannot
/// hold.
pub fn push_record(out: &mut Vec<u8>, stage: ShaderStage, bytes: &[u8]) -> bool {
    let Some(code) = stage_code(stage) else {
        return false;
    };
    if bytes.is_empty() || bytes.len() > MAX_RECORD as usize {
        return false;
    }
    out.reserve(RECORD_HEADER + bytes.len());
    out.push(code);
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&bytecode_hash(bytes).to_le_bytes());
    out.extend_from_slice(bytes);
    true
}

/// Parses and validates a pack (see the module docs). `torn_ok`: a truncated last record is
/// dropped instead of refusing the pack; the second value says whether one was.
pub fn parse(bytes: &[u8], torn_ok: bool) -> Result<(Pack, bool), PackError> {
    if bytes.len() > MAX_BYTES {
        return Err(PackError::TooLarge);
    }
    if bytes.len() < 8 || &bytes[..8] != MAGIC {
        return Err(PackError::Magic);
    }
    if bytes.len() < HEADER_BYTES {
        return Err(PackError::Truncated);
    }
    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if version != VERSION {
        return Err(PackError::Version(version));
    }
    let mut rest = &bytes[HEADER_BYTES..];
    let mut pack = Pack::default();
    let mut seen: BTreeMap<ShaderRef, ()> = BTreeMap::new();
    let mut records = 0usize;
    while !rest.is_empty() {
        if rest.len() < RECORD_HEADER {
            return if torn_ok {
                Ok((pack, true))
            } else {
                Err(PackError::Truncated)
            };
        }
        let stage = stage_of(rest[0]).ok_or(PackError::Field("shader stage"))?;
        let len = u32::from_le_bytes([rest[1], rest[2], rest[3], rest[4]]);
        if len == 0 || len > MAX_RECORD {
            return Err(PackError::Field("shader length"));
        }
        let mut h = [0u8; 8];
        h.copy_from_slice(&rest[5..13]);
        let hash = u64::from_le_bytes(h);
        let len = len as usize;
        if rest.len() - RECORD_HEADER < len {
            return if torn_ok {
                Ok((pack, true))
            } else {
                Err(PackError::Truncated)
            };
        }
        let body = &rest[RECORD_HEADER..RECORD_HEADER + len];
        if bytecode_hash(body) != hash {
            return Err(PackError::Field("shader hash"));
        }
        records += 1;
        if records > MAX_RECORDS {
            return Err(PackError::Count);
        }
        if seen.insert(ShaderRef::of(body), ()).is_none() {
            pack.bytes += len;
            pack.shaders.push(Shader {
                stage,
                bytes: body.to_vec(),
            });
        }
        rest = &rest[RECORD_HEADER + len..];
    }
    Ok((pack, false))
}

impl Pack {
    /// The encoding of every shader (in order), within the caps.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_BYTES + self.bytes + self.shaders.len() * 13);
        out.extend_from_slice(&header());
        for s in self.shaders.iter().take(MAX_RECORDS) {
            if out.len() + RECORD_HEADER + s.bytes.len() > MAX_BYTES {
                break;
            }
            push_record(&mut out, s.stage, &s.bytes);
        }
        out
    }

    /// The shaders by name.
    pub fn index(&self) -> BTreeMap<ShaderRef, &Shader> {
        self.shaders.iter().map(|s| (s.sref(), s)).collect()
    }

    /// The shaders `manifest` names that `packs` hold (the first pack holding one wins), in the
    /// order the app first used them (`Manifest::shaders_by_first_use`), within the caps: what
    /// the store keeps and a replay creates, in that order.
    pub fn ordered_for<'a>(manifest: &Manifest, packs: impl IntoIterator<Item = &'a Pack>) -> Pack {
        let mut have: BTreeMap<ShaderRef, &Shader> = BTreeMap::new();
        for p in packs {
            for s in &p.shaders {
                have.entry(s.sref()).or_insert(s);
            }
        }
        let mut out = Pack::default();
        for (r, _) in manifest.shaders_by_first_use() {
            if out.shaders.len() >= MAX_RECORDS {
                break;
            }
            let Some(s) = have.get(&r) else { continue };
            if HEADER_BYTES + out.bytes + (out.shaders.len() + 1) * RECORD_HEADER + s.bytes.len()
                > MAX_BYTES
            {
                continue;
            }
            out.bytes += s.bytes.len();
            out.shaders.push((*s).clone());
        }
        out
    }
}

/// Manifest entries a replay of `pack` can build (every shader they name is in it) that are not
/// in `covered` (what is known to be in the environment's Metal cache for this engine, GPU and
/// OS): the replay trigger's count.
pub fn misses(manifest: &Manifest, pack: &Pack, covered: &Manifest) -> usize {
    let have = pack.index();
    let named = |s: &ShaderRef| have.contains_key(s);
    let pipes = manifest
        .pipelines
        .iter()
        .filter(|p| !covered.pipelines.contains(*p))
        .filter(|p| {
            [Some(p.vs), p.ps, p.gs, p.hs, p.ds]
                .iter()
                .flatten()
                .all(named)
        })
        .count();
    let computes = manifest
        .computes
        .iter()
        .filter(|c| !covered.computes.contains(*c) && named(c))
        .count();
    pipes + computes
}

/// The manifest entries a replay of `pack` can build (what a finished replay adds to the
/// covered set).
pub fn replayable(manifest: &Manifest, pack: &Pack) -> Manifest {
    let have = pack.index();
    let named = |s: &ShaderRef| have.contains_key(s);
    let mut m = Manifest::default();
    for p in &manifest.pipelines {
        if [Some(p.vs), p.ps, p.gs, p.hs, p.ds]
            .iter()
            .flatten()
            .all(named)
        {
            m.pipelines.insert(p.clone());
        }
    }
    for c in &manifest.computes {
        if named(c) {
            m.computes.insert(*c);
        }
    }
    m
}

/// A replay's outcome: the `replay:` line the executor prints and writes to [`OUT_FILE`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayLine {
    /// Shaders created from the pack, and those whose translation failed.
    pub shaders: u64,
    pub failed: u64,
    /// Metal libraries compiled and pipelines built by the replay.
    pub libs: u64,
    pub pipes: u64,
    pub ms: u64,
    /// Stopped before the queue drained (a game started, the executor went).
    pub stopped: bool,
}

impl ReplayLine {
    pub fn line(&self) -> String {
        alloc::format!(
            "replay: v1 libs={} pipes={} ms={} stopped={} shaders={} failed={}",
            self.libs,
            self.pipes,
            self.ms,
            u8::from(self.stopped),
            self.shaders,
            self.failed
        )
    }

    /// Reads a line [`line`](Self::line) wrote (guest-writable: bounded, every field checked).
    pub fn parse(s: &str) -> Option<ReplayLine> {
        let rest = s.trim_end().strip_prefix("replay: v1 ")?;
        if rest.len() > 256 {
            return None;
        }
        let mut l = ReplayLine::default();
        let mut seen = 0u8;
        for kv in rest.split(' ') {
            let (k, v) = kv.split_once('=')?;
            let n: u64 = v.parse().ok()?;
            let bit = match k {
                "libs" => {
                    l.libs = n;
                    1
                }
                "pipes" => {
                    l.pipes = n;
                    2
                }
                "ms" => {
                    l.ms = n;
                    4
                }
                "stopped" => {
                    l.stopped = match n {
                        0 => false,
                        1 => true,
                        _ => return None,
                    };
                    8
                }
                "shaders" => {
                    l.shaders = n;
                    16
                }
                "failed" => {
                    l.failed = n;
                    32
                }
                _ => return None,
            };
            if seen & bit != 0 {
                return None;
            }
            seen |= bit;
        }
        (seen == 63).then_some(l)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Blend, COLOR_SLOTS, Pipeline, VERTEX_SLOTS};
    use alloc::vec;

    fn bytes(n: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| n.wrapping_add(i as u8)).collect()
    }

    fn pack_of(shaders: &[(ShaderStage, Vec<u8>)]) -> Vec<u8> {
        let mut out = header().to_vec();
        for (s, b) in shaders {
            assert!(push_record(&mut out, *s, b));
        }
        out
    }

    fn pipeline(vs: &[u8], ps: &[u8]) -> Pipeline {
        Pipeline {
            vs: ShaderRef::of(vs),
            ps: Some(ShaderRef::of(ps)),
            gs: None,
            hs: None,
            ds: None,
            layout: None,
            strides: [0; VERTEX_SLOTS],
            colors: [0; COLOR_SLOTS],
            depth: 0,
            blend: [Blend::default(); COLOR_SLOTS],
            alpha_to_coverage: false,
            points: false,
            zbias: false,
            samples: 1,
            sample_mask: u32::MAX,
            layer_class: 0,
            gs_topology: 0,
        }
    }

    #[test]
    fn round_trips_and_keeps_each_bytecode_once() {
        let (a, b) = (bytes(1, 40), bytes(2, 70));
        let raw = pack_of(&[
            (ShaderStage::Vertex, a.clone()),
            (ShaderStage::Pixel, b.clone()),
            (ShaderStage::Vertex, a.clone()),
        ]);
        let (p, torn) = parse(&raw, false).unwrap();
        assert!(!torn);
        assert_eq!(p.shaders.len(), 2);
        assert_eq!(p.bytes, 110);
        assert_eq!(p.shaders[1].stage, ShaderStage::Pixel);
        assert_eq!(parse(&p.encode(), false).unwrap().0, p);
        assert_eq!(parse(&header(), false).unwrap().0, Pack::default());
    }

    #[test]
    fn a_torn_tail_is_dropped_only_when_allowed() {
        let raw = pack_of(&[
            (ShaderStage::Vertex, bytes(1, 40)),
            (ShaderStage::Compute, bytes(9, 33)),
        ]);
        let first_end = HEADER_BYTES + RECORD_HEADER + 40;
        for n in HEADER_BYTES + 1..raw.len() {
            let cut = &raw[..n];
            if n == first_end {
                assert_eq!(parse(cut, false).unwrap().0.shaders.len(), 1);
                continue;
            }
            assert_eq!(parse(cut, false), Err(PackError::Truncated), "cut {n}");
            let (p, torn) = parse(cut, true).unwrap();
            assert!(torn, "cut {n}");
            assert_eq!(p.shaders.len(), usize::from(n > first_end), "cut {n}");
        }
        for n in 0..HEADER_BYTES {
            assert!(parse(&raw[..n], true).is_err(), "header cut {n}");
        }
    }

    #[test]
    fn hostile_fields_are_refused() {
        let good = pack_of(&[(ShaderStage::Vertex, bytes(1, 40))]);
        let with = |at: usize, v: &[u8]| {
            let mut b = good.clone();
            b[at..at + v.len()].copy_from_slice(v);
            b
        };
        assert_eq!(parse(&with(0, b"X"), true), Err(PackError::Magic));
        assert_eq!(
            parse(&with(8, &[2, 0, 0, 0]), true),
            Err(PackError::Version(2))
        );
        for stage in [6u8, 7, 255] {
            assert_eq!(
                parse(&with(12, &[stage]), true),
                Err(PackError::Field("shader stage"))
            );
        }
        assert_eq!(
            parse(&with(13, &0u32.to_le_bytes()), true),
            Err(PackError::Field("shader length"))
        );
        assert_eq!(
            parse(&with(13, &(MAX_RECORD + 1).to_le_bytes()), true),
            Err(PackError::Field("shader length"))
        );
        // a hash that does not match the bytes, and bytes changed under their hash
        assert_eq!(
            parse(&with(17, &[0xff]), true),
            Err(PackError::Field("shader hash"))
        );
        assert_eq!(
            parse(&with(30, &[0xff]), true),
            Err(PackError::Field("shader hash"))
        );
        assert_eq!(
            parse(&vec![0u8; MAX_BYTES + 1], true),
            Err(PackError::TooLarge)
        );
        // a mesh-pipeline stage is never written
        assert!(!push_record(&mut Vec::new(), ShaderStage::Mesh, &[1]));
        assert!(!push_record(&mut Vec::new(), ShaderStage::Vertex, &[]));
    }

    #[test]
    fn the_record_count_is_capped() {
        let mut raw = header().to_vec();
        for n in 0..=MAX_RECORDS as u32 {
            assert!(push_record(&mut raw, ShaderStage::Pixel, &n.to_le_bytes()));
        }
        assert_eq!(parse(&raw, false), Err(PackError::Count));
    }

    #[test]
    fn the_store_pack_follows_first_use_and_keeps_only_named_shaders() {
        let (v1, p1, v2, p2, stray) = (
            bytes(1, 8),
            bytes(2, 8),
            bytes(3, 8),
            bytes(4, 8),
            bytes(5, 8),
        );
        let mut m = Manifest::default();
        let (a, b) = (pipeline(&v1, &p1), pipeline(&v2, &p2));
        m.pipelines.insert(a.clone());
        m.pipelines.insert(b.clone());
        m.first_use.insert(b, 0);
        m.first_use.insert(a, 1);
        let one = parse(
            &pack_of(&[
                (ShaderStage::Vertex, v1.clone()),
                (ShaderStage::Pixel, p1.clone()),
                (ShaderStage::Pixel, stray),
            ]),
            false,
        )
        .unwrap()
        .0;
        let two = parse(
            &pack_of(&[
                (ShaderStage::Vertex, v2.clone()),
                (ShaderStage::Pixel, p2.clone()),
            ]),
            false,
        )
        .unwrap()
        .0;
        let store = Pack::ordered_for(&m, [&one, &two]);
        // b's shaders first (ordinal 0), then a's (1); within one ordinal by name
        let mut order: Vec<&Vec<u8>> = store.shaders.iter().map(|s| &s.bytes).collect();
        order[..2].sort();
        order[2..].sort();
        assert_eq!(order, vec![&v2, &p2, &v1, &p1]);
        assert_eq!(store.bytes, 32);
    }

    #[test]
    fn misses_count_buildable_entries_outside_the_covered_set() {
        let (v1, p1, v2, p2) = (bytes(1, 8), bytes(2, 8), bytes(3, 8), bytes(4, 8));
        let mut m = Manifest::default();
        let (a, b) = (pipeline(&v1, &p1), pipeline(&v2, &p2));
        m.pipelines.insert(a.clone());
        m.pipelines.insert(b.clone());
        let cs = bytes(7, 12);
        m.computes.insert(ShaderRef::of(&cs));
        // b's pixel shader is not in the pack: never counted
        let pack = parse(
            &pack_of(&[
                (ShaderStage::Vertex, v1),
                (ShaderStage::Pixel, p1),
                (ShaderStage::Vertex, v2),
                (ShaderStage::Compute, cs),
            ]),
            false,
        )
        .unwrap()
        .0;
        assert_eq!(misses(&m, &pack, &Manifest::default()), 2);
        let covered = replayable(&m, &pack);
        assert!(covered.pipelines.contains(&a) && !covered.pipelines.contains(&b));
        assert_eq!(misses(&m, &pack, &covered), 0);
    }

    #[test]
    fn replay_lines_round_trip_and_bad_ones_are_refused() {
        let l = ReplayLine {
            shaders: 300,
            failed: 2,
            libs: 280,
            pipes: 911,
            ms: 64_000,
            stopped: true,
        };
        assert_eq!(
            l.line(),
            "replay: v1 libs=280 pipes=911 ms=64000 stopped=1 shaders=300 failed=2"
        );
        assert_eq!(
            ReplayLine::parse(&alloc::format!("{}\n", l.line())),
            Some(l)
        );
        for bad in [
            "replay: v2 libs=1 pipes=1 ms=1 stopped=0 shaders=1 failed=0",
            "replay: v1 libs=1 pipes=1 ms=1 stopped=2 shaders=1 failed=0",
            "replay: v1 libs=1 pipes=1 ms=1 stopped=0 shaders=1",
            "replay: v1 libs=1 libs=1 pipes=1 ms=1 stopped=0 shaders=1 failed=0",
            "replay: v1 libs=x pipes=1 ms=1 stopped=0 shaders=1 failed=0",
            "replay: v1 libs=1 pipes=1 ms=1 stopped=0 shaders=1 failed=0 more=1",
        ] {
            assert_eq!(ReplayLine::parse(bad), None, "{bad}");
        }
    }
}
