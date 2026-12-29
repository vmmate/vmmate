//! The completeness stats line (OBS1, docs/designs/frame-metrics.md "Completeness stats line"):
//! one fixed, versioned, machine-readable line per counting source, every
//! [`DEFAULT_PERIOD_S`] seconds of wall time, at the source's start and at its detach, printed
//! also when every count is 0, so a run killed at any point keeps its last totals in the log
//! and "no line" always means "not counted" (an older engine, `VMMATE_STATS_LINE=0`), never
//! "clean".
//!
//! ```text
//! vmmate-stats v1 src=exec pid=812 id=1 why=tick seq=2 t=60.0 dt=30.0 cmds=91234/40211 ... err.Shader=1520/760
//! ```
//!
//! Every counter is `key=<total>/<delta>`: the total since the source started and its change
//! since the source's previous line (`dt` seconds earlier), so a parser gets per-interval
//! rates from one line. Keys come in a fixed order per source; `err.<Kind>` keys (the
//! executor's most frequent error kinds) come last. A parser accepts unknown keys and treats a
//! missing key as 0; a change to an existing key's meaning bumps the version.
//!
//! This module is the format and the delta bookkeeping only (no clock, no thread, no I/O): the
//! writers are vmmate-display's (the executor and OpenGL, unix side) and vmmate-d3d's (the
//! Direct3D face, PE side).

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

/// The line's first words: the marker and the format version.
pub const PREFIX: &str = "vmmate-stats v1";

/// Seconds between two periodic lines unless the switch says otherwise.
pub const DEFAULT_PERIOD_S: u64 = 30;

/// Bounds of `VMMATE_STATS_LINE=<seconds>`.
pub const MIN_PERIOD_S: u64 = 5;
pub const MAX_PERIOD_S: u64 = 3600;

/// `err.<Kind>` keys per line: the most frequent kinds by total.
pub const TOP_KINDS: usize = 4;

/// The longest line, its newline included: one write of at most this many bytes to a pipe is
/// atomic (PIPE_BUF: 512 on macOS), so lines of different processes never mix. A longer line
/// is split into parts, each with the same header and `part=<k>/<n>` after `dt=` (part k of
/// n); the n parts with one `seq` are one record, and fewer than n is a cut record.
pub const MAX_LINE: usize = 512;

/// Room a split line keeps for ` part=<k>/<n>`.
const PART_RESERVE: usize = " part=999/999".len();

/// The period the switch `VMMATE_STATS_LINE` asks for, in seconds;
/// None: off (`0`). Unset, empty, `1` or a value that does not parse: the default; other
/// numbers are clamped to [`MIN_PERIOD_S`]..=[`MAX_PERIOD_S`].
pub fn period_from(v: Option<&str>) -> Option<u64> {
    let v = v.map(str::trim).unwrap_or("");
    match v.parse::<u64>() {
        Ok(0) => None,
        Ok(1) | Err(_) => Some(DEFAULT_PERIOD_S),
        Ok(n) => Some(n.clamp(MIN_PERIOD_S, MAX_PERIOD_S)),
    }
}

/// Why a line was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The source started (all totals 0 or nearly).
    Start,
    /// The periodic line.
    Tick,
    /// The source ended cleanly (an executor's detach); the periodic line is the record, this
    /// one is a bonus a killed run does not have.
    Detach,
}

impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Why::Start => "start",
            Why::Tick => "tick",
            Why::Detach => "detach",
        }
    }
}

/// One source's line state: when it started, its previous line's time and totals, and the
/// line number. Owned by the writer (behind a lock the counting threads never take).
#[derive(Debug)]
pub struct Source {
    src: &'static str,
    start_ms: u64,
    last_ms: u64,
    seq: u64,
    prev: Vec<u64>,
    prev_kinds: Vec<u64>,
}

impl Source {
    /// A source named `src` (`exec`, `d3d`, `gl`) that started at `start_ms` (any monotonic
    /// clock, the same one later calls use).
    pub fn new(src: &'static str, start_ms: u64) -> Source {
        Source {
            src,
            start_ms,
            last_ms: start_ms,
            seq: 0,
            prev: Vec::new(),
            prev_kinds: Vec::new(),
        }
    }

    /// Lines written so far.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Writes one line into `out` (cleared first, ends with `\n`; parts of at most
    /// [`MAX_LINE`] bytes, each its own line, when longer) and makes these totals the
    /// previous ones. `ids`: identity keys after `src` (`pid`, `app`, `id`, `wpid`), printed
    /// as plain values. `keys` and `totals`: the counters, in order (a shorter `totals` prints
    /// the missing ones as 0). `kinds`: (kind, total) of every error kind, the same kinds in
    /// the same order on every call; the [`TOP_KINDS`] largest non-zero ones are printed
    /// (ties by name). Totals only grow; a smaller one than before reads as a delta of 0.
    #[allow(
        clippy::too_many_arguments,
        reason = "one line's parts, each a different kind of field"
    )]
    pub fn line(
        &mut self,
        out: &mut String,
        ids: &[(&str, u64)],
        why: Why,
        now_ms: u64,
        keys: &[&str],
        totals: &[u64],
        kinds: &[(&str, u64)],
    ) {
        out.clear();
        let t = now_ms.saturating_sub(self.start_ms);
        let dt = now_ms.saturating_sub(self.last_ms);
        let mut head = String::with_capacity(160);
        let _ = write!(head, "{PREFIX} src={}", self.src);
        for (k, v) in ids {
            let _ = write!(head, " {k}={v}");
        }
        let _ = write!(head, " why={} seq={}", why.as_str(), self.seq);
        tenths(&mut head, " t=", t);
        tenths(&mut head, " dt=", dt);
        let mut fields = String::with_capacity(512);
        let mut ends = Vec::with_capacity(keys.len() + TOP_KINDS);
        self.prev.resize(keys.len(), 0);
        for (i, k) in keys.iter().enumerate() {
            let v = totals.get(i).copied().unwrap_or(0);
            let d = v.saturating_sub(self.prev[i]);
            self.prev[i] = v;
            let _ = write!(fields, " {k}={v}/{d}");
            ends.push(fields.len());
        }
        self.prev_kinds.resize(kinds.len(), 0);
        let mut top: [Option<usize>; TOP_KINDS] = [None; TOP_KINDS];
        for (i, &(name, n)) in kinds.iter().enumerate() {
            if n == 0 {
                continue;
            }
            let better = |j: usize| {
                let (jn, jv) = kinds[j];
                n > jv || (n == jv && name < jn)
            };
            if let Some(pos) = top.iter().position(|s| s.is_none_or(better)) {
                top.copy_within(pos..TOP_KINDS - 1, pos + 1);
                top[pos] = Some(i);
            }
        }
        for i in top.into_iter().flatten() {
            let (name, n) = kinds[i];
            let _ = write!(
                fields,
                " err.{name}={n}/{}",
                n.saturating_sub(self.prev_kinds[i])
            );
            ends.push(fields.len());
        }
        for (p, &(_, n)) in self.prev_kinds.iter_mut().zip(kinds) {
            *p = n;
        }
        if head.len() + fields.len() < MAX_LINE {
            out.push_str(&head);
            out.push_str(&fields);
            out.push('\n');
        } else {
            // cut first (room for " part=<k>/<n>" with up to 3 digits each), then write
            let room = (MAX_LINE - 1).saturating_sub(head.len() + PART_RESERVE);
            let mut cuts = Vec::new();
            let mut start = 0;
            while start < fields.len() {
                let (mut fit, mut first) = (None, None);
                for &e in ends.iter().filter(|&&e| e > start) {
                    first.get_or_insert(e);
                    if e - start > room {
                        break;
                    }
                    fit = Some(e);
                }
                let end = fit.or(first).unwrap_or(fields.len());
                cuts.push((start, end));
                start = end;
            }
            let n = cuts.len();
            for (k, (a, b)) in cuts.into_iter().enumerate() {
                let _ = write!(out, "{head} part={}/{n}", k + 1);
                out.push_str(&fields[a..b]);
                out.push('\n');
            }
        }
        self.last_ms = now_ms;
        self.seq += 1;
    }
}

/// ` <label><ms as seconds with one decimal>`.
fn tenths(out: &mut String, label: &str, ms: u64) {
    let _ = write!(out, "{label}{}.{}", ms / 1000, ms % 1000 / 100);
}

/// The fields of one stats line, for parsers and tests: `(key, total, delta)` of every
/// counter, identity keys as `(key, value, 0)` and `t`/`dt` as `(key, tenths of a second, 0)`
/// (`src` and `why` as 0, a split line's `part` as `("part", k, n)`); None when `line` is not
/// a version 1 stats line.
pub fn parse(line: &str) -> Option<Vec<(&str, u64, u64)>> {
    let rest = line.trim_end().strip_prefix(PREFIX)?.strip_prefix(' ')?;
    let mut v = Vec::new();
    for w in rest.split(' ') {
        let (k, val) = w.split_once('=')?;
        match val.split_once('/') {
            Some((a, b)) => v.push((k, a.parse().ok()?, b.parse().ok()?)),
            None => {
                let n = match val.split_once('.') {
                    Some((s, d)) => s
                        .parse::<u64>()
                        .ok()?
                        .checked_mul(10)?
                        .checked_add(d.parse().ok()?)?,
                    None => val.parse().unwrap_or(0),
                };
                v.push((k, n, 0));
            }
        }
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: &[&str] = &["cmds", "draws", "errors"];

    fn kinds(a: u64, b: u64, c: u64) -> [(&'static str, u64); 3] {
        [("Shader", a), ("UnknownId", b), ("NoState", c)]
    }

    /// The executor's line at the largest values every field can hold still writes lines of
    /// at most MAX_LINE bytes, split into numbered parts that together hold every key once.
    #[test]
    fn worst_case_lines_fit_one_atomic_write() {
        let keys = [
            "cmds",
            "draws",
            "presents",
            "errors",
            "xlate_fail",
            "xlate_fail_dxbc",
            "xlate_fail_dxil",
            "xlate_fail_append",
            "gpu_hangs",
            "indirect_dropped",
            "indirect_splits",
        ];
        let kinds: alloc::vec::Vec<(&str, u64)> = [
            "UnknownId",
            "WrongKind",
            "BadOffset",
            "UnsupportedFormat",
            "UnsupportedCommand",
            "ShaderTranslation",
        ]
        .iter()
        .map(|&k| (k, u64::MAX))
        .collect();
        let ids = [
            ("pid", u64::from(u32::MAX)),
            ("app", u64::from(u32::MAX)),
            ("id", u64::MAX),
        ];
        let mut s = Source::new("exec", 0);
        s.seq = u64::MAX - 1;
        let mut out = String::new();
        s.line(
            &mut out,
            &ids,
            Why::Detach,
            u64::MAX,
            &keys,
            &[u64::MAX; 11],
            &kinds,
        );
        let lines: alloc::vec::Vec<&str> = out.split_inclusive('\n').collect();
        assert!(lines.len() > 1, "{out}");
        let mut seen = alloc::vec::Vec::new();
        for (i, l) in lines.iter().enumerate() {
            assert!(l.len() <= MAX_LINE, "{} bytes: {l}", l.len());
            assert!(l.ends_with('\n'));
            let f = parse(l).expect("each part parses");
            assert!(
                f.contains(&("part", i as u64 + 1, lines.len() as u64)),
                "{l}"
            );
            assert!(f.contains(&("seq", u64::MAX - 1, 0)), "{l}");
            seen.extend(
                f.iter()
                    .map(|&(k, ..)| k)
                    .filter(|k| keys.contains(k) || k.starts_with("err.")),
            );
        }
        let mut want: alloc::vec::Vec<&str> = keys.to_vec();
        want.extend([
            "err.BadOffset",
            "err.ShaderTranslation",
            "err.UnknownId",
            "err.UnsupportedCommand",
        ]);
        seen.sort_unstable();
        want.sort_unstable();
        assert_eq!(seen, want, "every key once, top kinds by name on a tie");
        let mut one = String::new();
        Source::new("gl", 0).line(
            &mut one,
            &[("pid", 1), ("id", 0)],
            Why::Tick,
            30_000,
            &keys[..4],
            &[7; 4],
            &[],
        );
        assert!(!one.contains("part="), "a short line is not split: {one}");
    }

    #[test]
    fn exact_text_and_deltas() {
        let mut s = Source::new("exec", 1_000);
        let mut out = String::new();
        let ids = [("pid", 812), ("id", 1)];
        s.line(
            &mut out,
            &ids,
            Why::Start,
            1_000,
            KEYS,
            &[0, 0, 0],
            &kinds(0, 0, 0),
        );
        assert_eq!(
            out,
            "vmmate-stats v1 src=exec pid=812 id=1 why=start seq=0 t=0.0 dt=0.0 cmds=0/0 draws=0/0 errors=0/0\n"
        );
        s.line(
            &mut out,
            &ids,
            Why::Tick,
            31_000,
            KEYS,
            &[100, 40, 7],
            &kinds(5, 2, 0),
        );
        assert_eq!(
            out,
            "vmmate-stats v1 src=exec pid=812 id=1 why=tick seq=1 t=30.0 dt=30.0 cmds=100/100 draws=40/40 errors=7/7 err.Shader=5/5 err.UnknownId=2/2\n"
        );
        s.line(
            &mut out,
            &ids,
            Why::Detach,
            45_550,
            KEYS,
            &[160, 40, 9],
            &kinds(5, 4, 0),
        );
        assert_eq!(
            out,
            "vmmate-stats v1 src=exec pid=812 id=1 why=detach seq=2 t=44.5 dt=14.5 cmds=160/60 draws=40/0 errors=9/2 err.Shader=5/0 err.UnknownId=4/2\n"
        );
        assert_eq!(s.seq(), 3);
    }

    /// A source with nothing counted still prints every key (the zero-count run).
    #[test]
    fn zero_counts_still_print() {
        let mut s = Source::new("d3d", 0);
        let mut out = String::new();
        for i in 1..=3 {
            s.line(
                &mut out,
                &[("wpid", 32)],
                Why::Tick,
                i * 30_000,
                KEYS,
                &[],
                &[],
            );
            let f = parse(&out).expect("a stats line");
            for k in KEYS {
                assert!(f.contains(&(k, 0, 0)), "{k} in {out}");
            }
            assert!(f.contains(&("seq", i - 1, 0)), "{out}");
            assert!(f.contains(&("dt", 300, 0)), "{out}");
        }
    }

    #[test]
    fn top_kinds_by_total_then_name() {
        let mut s = Source::new("exec", 0);
        let mut out = String::new();
        let k = [("E", 1), ("A", 3), ("D", 3), ("C", 0), ("B", 9), ("F", 2)];
        s.line(&mut out, &[], Why::Tick, 0, &[], &[], &k);
        assert!(
            out.ends_with(" err.B=9/9 err.A=3/3 err.D=3/3 err.F=2/2\n"),
            "{out}"
        );
        // deltas per kind, also for a kind that was not printed before
        let k = [("E", 30), ("A", 3), ("D", 3), ("C", 0), ("B", 9), ("F", 2)];
        s.line(&mut out, &[], Why::Tick, 0, &[], &[], &k);
        assert!(
            out.ends_with(" err.E=30/29 err.B=9/0 err.A=3/0 err.D=3/0\n"),
            "{out}"
        );
    }

    /// A total that goes down (a counter source replaced) never prints a wrapped delta.
    #[test]
    fn smaller_total_reads_as_zero_delta() {
        let mut s = Source::new("gl", 0);
        let mut out = String::new();
        s.line(&mut out, &[], Why::Tick, 0, KEYS, &[10, 10, 10], &[]);
        s.line(&mut out, &[], Why::Tick, 0, KEYS, &[4, 12, 10], &[]);
        assert!(out.contains(" cmds=4/0 draws=12/2 errors=10/0"), "{out}");
    }

    #[test]
    fn switch_values() {
        assert_eq!(period_from(None), Some(30));
        assert_eq!(period_from(Some("")), Some(30));
        assert_eq!(period_from(Some("1")), Some(30));
        assert_eq!(period_from(Some("yes")), Some(30));
        assert_eq!(period_from(Some("0")), None);
        assert_eq!(period_from(Some(" 0 ")), None);
        assert_eq!(period_from(Some("2")), Some(5));
        assert_eq!(period_from(Some("10")), Some(10));
        assert_eq!(period_from(Some("99999")), Some(3600));
    }

    #[test]
    fn parse_rejects_other_lines() {
        assert!(parse("winemagic gpu 1: detached after 3 commands").is_none());
        assert!(parse("vmmate-stats v2 src=exec").is_none());
        assert!(parse("vmmate-stats v1 src=exec cmds=1/x").is_none());
        assert!(parse("vmmate-stats v1 src=exec t=99999999999999999999.5").is_none());
        assert!(parse("vmmate-stats v1 src=exec t=1844674407370955161.6").is_none());
    }
}
