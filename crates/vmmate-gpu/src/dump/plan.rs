//! The frame dump's request, sampling plans, budget and file names (no Metal, so the
//! rules a hostile request or a huge resource meets are unit-tested on any host).
//!
//! The request (one line of `<prefix>/drive_c/vmmate/gpu-dump`):
//! `<ahead> <first pass> <passes> [d=<first>:<count>] [what=color,depth,uav,srv] [cap=<size>]
//! [budget=<size>]`; sizes take `k`, `m` or `g` (a bare number is MiB).

use std::fmt;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
/// Bytes one capture may copy before it is row-sampled (default, smallest, largest).
pub const DEFAULT_CAP: u64 = 64 * MIB;
pub const MIN_CAP: u64 = 64 * KIB;
pub const MAX_CAP: u64 = 256 * MIB;
/// Bytes all captures of one frame may hold (default, smallest, largest); never above an
/// eighth of the host's memory or half the GPU's free working set ([`DumpRequest::fit`]).
pub const DEFAULT_BUDGET: u64 = GIB;
pub const MIN_BUDGET: u64 = 16 * MIB;
pub const MAX_BUDGET: u64 = 2 * GIB;
/// Frames a request may look ahead.
pub const MAX_AHEAD: u64 = 100_000;
/// Longest request line read.
pub const MAX_SPEC: usize = 256;
/// Most rows (blits) one row-sampled capture copies.
pub const MAX_ROWS: u64 = 4096;
/// A sampled buffer copies chunks of this size, at most `MAX_CHUNKS` of them.
pub const CHUNK: u64 = 64 * KIB;
pub const MAX_CHUNKS: u64 = 1024;
/// Shared buffers are allocated in whole pages (16 KiB on Apple GPUs): the budget counts them.
pub const PAGE: u64 = 16 * KIB;
/// Copy commands all captures of one frame may encode (row-sampled captures issue one per row).
pub const MAX_BLITS: u64 = 65_536;

/// Events `first..first + count` of a frame (render passes or compute dispatches).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Window {
    pub first: u32,
    pub count: u32,
}

impl Window {
    pub fn contains(&self, i: u32) -> bool {
        i >= self.first && i - self.first < self.count
    }
}

/// What a pass in the window copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct What {
    pub color: bool,
    pub depth: bool,
    pub uav: bool,
    /// A dispatch's inputs: its shader resource views and constant buffers (never by
    /// default: only when named).
    pub srv: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DumpRequest {
    /// Frames after the request is read (at least 1).
    pub ahead: u64,
    pub passes: Window,
    pub dispatches: Window,
    pub what: What,
    pub cap: u64,
    pub budget: u64,
}

/// `<digits>[k|m|g]` (a bare number is MiB), in bytes.
fn size(v: &str) -> Option<u64> {
    let (num, unit) = match v.as_bytes().last()?.to_ascii_lowercase() {
        b'k' => (&v[..v.len() - 1], KIB),
        b'm' => (&v[..v.len() - 1], MIB),
        b'g' => (&v[..v.len() - 1], GIB),
        _ => (v, MIB),
    };
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) || num.len() > 12 {
        return None;
    }
    num.parse::<u64>().ok()?.checked_mul(unit)
}

fn number<T: std::str::FromStr>(v: &str) -> Option<T> {
    (!v.is_empty() && v.len() <= 10 && v.bytes().all(|b| b.is_ascii_digit()))
        .then(|| v.parse().ok())
        .flatten()
}

impl DumpRequest {
    /// Parses a request line; the error names the first bad token.
    pub fn parse(spec: &str) -> Result<DumpRequest, String> {
        if spec.len() > MAX_SPEC {
            return Err(format!("longer than {MAX_SPEC} bytes"));
        }
        let mut words = spec.split_ascii_whitespace();
        let mut pos = [0u64; 3];
        for (i, p) in pos.iter_mut().enumerate() {
            let w = words
                .next()
                .ok_or("expected <ahead> <first pass> <passes>")?;
            *p = match i {
                0 => number::<u64>(w).filter(|&a| a <= MAX_AHEAD),
                _ => number::<u32>(w).map(u64::from),
            }
            .ok_or_else(|| format!("bad number {w:?}"))?;
        }
        let mut r = DumpRequest {
            ahead: pos[0].max(1),
            passes: Window {
                first: pos[1] as u32,
                count: pos[2] as u32,
            },
            dispatches: Window::default(),
            what: What {
                color: true,
                depth: true,
                uav: true,
                srv: false,
            },
            cap: DEFAULT_CAP,
            budget: DEFAULT_BUDGET,
        };
        for w in words {
            let bad = || format!("bad token {w:?}");
            let (k, v) = w.split_once('=').ok_or_else(bad)?;
            match k {
                "d" => {
                    let (f, c) = v.split_once(':').ok_or_else(bad)?;
                    r.dispatches = Window {
                        first: number(f).ok_or_else(bad)?,
                        count: number(c).ok_or_else(bad)?,
                    };
                }
                "what" => {
                    r.what = What {
                        color: false,
                        depth: false,
                        uav: false,
                        srv: false,
                    };
                    for part in v.split(',') {
                        match part {
                            "color" => r.what.color = true,
                            "depth" => r.what.depth = true,
                            "uav" => r.what.uav = true,
                            "srv" => r.what.srv = true,
                            _ => return Err(bad()),
                        }
                    }
                }
                "cap" => {
                    r.cap = size(v)
                        .filter(|s| (MIN_CAP..=MAX_CAP).contains(s))
                        .ok_or_else(|| format!("{} (64k to 256m)", bad()))?;
                }
                "budget" => {
                    r.budget = size(v)
                        .filter(|s| (MIN_BUDGET..=MAX_BUDGET).contains(s))
                        .ok_or_else(|| format!("{} (16m to 2g)", bad()))?;
                }
                _ => return Err(bad()),
            }
        }
        Ok(r)
    }

    /// The budget, at most an eighth of `memory` (the host's RAM) and half of `gpu_room`
    /// (the device's recommended working set minus what it has allocated), never under
    /// [`MIN_BUDGET`]; 0: unknown.
    pub fn fit(&mut self, memory: u64, gpu_room: u64) {
        if memory > 0 {
            self.budget = self.budget.min((memory / 8).max(MIN_BUDGET));
        }
        if gpu_room > 0 {
            self.budget = self.budget.min((gpu_room / 2).max(MIN_BUDGET));
        }
    }
}

impl fmt::Display for DumpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let w = &self.what;
        let what: Vec<&str> = [
            (w.color, "color"),
            (w.depth, "depth"),
            (w.uav, "uav"),
            (w.srv, "srv"),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, n)| *n)
        .collect();
        write!(
            f,
            "passes {}+{} dispatches {}+{} what={} cap={}k budget={}m",
            self.passes.first,
            self.passes.count,
            self.dispatches.first,
            self.dispatches.count,
            if what.is_empty() {
                "-".into()
            } else {
                what.join(",")
            },
            self.cap / KIB,
            self.budget / MIB
        )
    }
}

/// How much of a resource a capture copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sample {
    /// Everything.
    Full,
    /// Rows `0, step, 2 * step, ...` of the image rows (3D slices and array images one
    /// after another), `rows` of them.
    Rows { step: u64, rows: u64 },
    /// Buffers: `chunks` chunks of `CHUNK` bytes, `step` bytes apart from the start.
    Chunks { step: u64, chunks: u64 },
}

impl fmt::Display for Sample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Sample::Full => f.write_str("full"),
            Sample::Rows { step, rows } => write!(f, "rows/{step}x{rows}"),
            Sample::Chunks { step, chunks } => write!(f, "chunks/{step}x{chunks}"),
        }
    }
}

/// A capture's plan: its sampling and the bytes it copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub sample: Sample,
    pub bytes: u64,
    /// What the whole resource would take.
    pub full: u64,
}

/// An image of `images` x `rows` rows of `row` bytes under `cap`: whole, or every k-th
/// row (at least one row, at most [`MAX_ROWS`]).
pub fn plan_image(row: u64, rows: u64, images: u64, cap: u64) -> Plan {
    let total = rows.saturating_mul(images);
    let full = row.saturating_mul(total);
    if full <= cap || total == 0 {
        return Plan {
            sample: Sample::Full,
            bytes: full,
            full,
        };
    }
    let most = (cap / row.max(1)).clamp(1, MAX_ROWS);
    let step = total.div_ceil(most);
    let taken = total.div_ceil(step);
    Plan {
        sample: Sample::Rows { step, rows: taken },
        bytes: taken * row,
        full,
    }
}

/// `len` bytes of a buffer under `cap`: whole, or evenly spaced [`CHUNK`]s.
pub fn plan_buffer(len: u64, cap: u64) -> Plan {
    if len <= cap {
        return Plan {
            sample: Sample::Full,
            bytes: len,
            full: len,
        };
    }
    let chunks = (cap / CHUNK).clamp(1, MAX_CHUNKS);
    let step = if chunks > 1 {
        ((len - CHUNK) / (chunks - 1)) & !3
    } else {
        0
    };
    Plan {
        sample: Sample::Chunks { step, chunks },
        bytes: chunks * CHUNK,
        full: len,
    }
}

/// A buffer range widened to 4-byte boundaries (Metal's buffer copies on macOS) and kept
/// inside `buf_len`: (offset, length).
pub fn align4(offset: u64, len: u64, buf_len: u64) -> (u64, u64) {
    let start = (offset & !3).min(buf_len & !3);
    let end = offset.saturating_add(len).saturating_add(3) & !3;
    let end = end.min(buf_len & !3).max(start);
    (start, end - start)
}

/// Bytes the captures of one frame may hold (counted in whole pages) and the copy commands
/// they may encode ([`MAX_BLITS`]).
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub limit: u64,
    pub used: u64,
    pub blits: u64,
}

impl Budget {
    pub fn new(limit: u64) -> Budget {
        Budget {
            limit,
            used: 0,
            blits: 0,
        }
    }

    /// Takes `bytes` (page-rounded) and `blits` copy commands if both fit.
    pub fn take(&mut self, bytes: u64, blits: u64) -> bool {
        let b = bytes.div_ceil(PAGE).saturating_mul(PAGE);
        match (self.used.checked_add(b), self.blits.checked_add(blits)) {
            (Some(n), Some(k)) if n <= self.limit && k <= MAX_BLITS => {
                self.used = n;
                self.blits = k;
                true
            }
            _ => false,
        }
    }
}

/// An event of the dumped frame: a render pass or a compute dispatch, by its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ev {
    Pass(u32),
    Dispatch(u32),
    /// The dumped frame's Present (its presented image).
    Present,
}

impl Ev {
    pub fn kind(self) -> &'static str {
        match self {
            Ev::Pass(_) => "pass",
            Ev::Dispatch(_) => "dispatch",
            Ev::Present => "present",
        }
    }

    pub fn index(self) -> u32 {
        match self {
            Ev::Pass(i) | Ev::Dispatch(i) => i,
            Ev::Present => 0,
        }
    }

    fn label(self) -> String {
        match self {
            Ev::Pass(i) => format!("p{i:04}"),
            Ev::Dispatch(i) => format!("d{i:05}"),
            Ev::Present => "present".into(),
        }
    }
}

/// Letters and digits only (format names are Rust Debug names).
fn clean(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .take(32)
        .collect()
}

/// The file of one capture: `<event>-<what>-<format>-<w>x<h>[x<d>].raw`, buffers
/// `<event>-<what>-buf-<len>.raw` (typed buffer views: their format after `buf`).
pub fn file_name(ev: Ev, what: &str, format: &str, dims: (u32, u32, u32)) -> String {
    let (w, h, d) = dims;
    let size = if d > 1 {
        format!("{w}x{h}x{d}")
    } else {
        format!("{w}x{h}")
    };
    format!(
        "{}-{}-{}-{size}.raw",
        ev.label(),
        clean(what),
        clean(format)
    )
}

pub fn buffer_name(ev: Ev, what: &str, format: Option<&str>, len: u64) -> String {
    match format {
        Some(f) => format!("{}-{}-buf{}-{len}.raw", ev.label(), clean(what), clean(f)),
        None => format!("{}-{}-buf-{len}.raw", ev.label(), clean(what)),
    }
}

/// `events.tsv`'s header: every pass and dispatch of the dumped frame.
pub const EVENTS_HEADER: &str = "seq\tkind\tindex\tpass\tsig\tcaptured\tinfo";
/// `captures.tsv`'s header: every capture or skip.
pub const CAPTURES_HEADER: &str =
    "seq\tkind\tindex\twhat\tshape\tformat\tw\th\td\tfull_bytes\tbytes\tsample\tfile\tstatus";

/// One `captures.tsv` row.
pub struct CaptureRow<'a> {
    pub seq: u32,
    pub ev: Ev,
    pub what: &'a str,
    /// `2d`, `array`, `cube`, `3d` or `buffer`.
    pub shape: &'a str,
    pub format: &'a str,
    pub dims: (u32, u32, u32),
    pub plan: Option<Plan>,
    pub file: &'a str,
    pub status: &'a str,
}

impl fmt::Display for CaptureRow<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (w, h, d) = self.dims;
        let (full, bytes, sample) = match self.plan {
            Some(p) => (p.full, p.bytes, p.sample.to_string()),
            None => (0, 0, "-".into()),
        };
        write!(
            f,
            "{}\t{}\t{}\t{}\t{}\t{}\t{w}\t{h}\t{d}\t{full}\t{bytes}\t{sample}\t{}\t{}",
            self.seq,
            self.ev.kind(),
            self.ev.index(),
            clean(self.what),
            self.shape,
            clean(self.format),
            if self.file.is_empty() { "-" } else { self.file },
            self.status
        )
    }
}

/// `v`'s Debug form, at most `max` bytes: formatting stops there, so a command with a large
/// payload never builds its whole text.
pub fn debug_bounded(v: &dyn fmt::Debug, max: usize) -> String {
    struct Bounded(String, usize);
    impl fmt::Write for Bounded {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            let room = self.1 - self.0.len();
            if s.len() <= room {
                self.0.push_str(s);
                return Ok(());
            }
            let mut end = room;
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            self.0.push_str(&s[..end]);
            Err(fmt::Error)
        }
    }
    let mut b = Bounded(String::new(), max);
    let _ = fmt::write(&mut b, format_args!("{v:?}"));
    b.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_lines_stop_at_their_bound() {
        let big = vec![7u8; 1 << 20];
        let s = debug_bounded(&big, 4000);
        assert_eq!(s.len(), 4000);
        assert!(s.starts_with("[7, 7"));
        assert_eq!(debug_bounded(&"é".repeat(10), 4), "\"é");
        assert_eq!(debug_bounded(&3u8, 4000), "3");
    }

    #[test]
    fn todays_three_numbers_still_mean_a_pass_window() {
        let r = DumpRequest::parse("60 0 200\n").unwrap();
        assert_eq!(r.ahead, 60);
        assert_eq!(
            r.passes,
            Window {
                first: 0,
                count: 200
            }
        );
        assert_eq!(r.dispatches.count, 0);
        assert!(r.what.color && r.what.depth && r.what.uav && !r.what.srv);
        assert_eq!((r.cap, r.budget), (DEFAULT_CAP, DEFAULT_BUDGET));
        assert_eq!(DumpRequest::parse("0 1 2").unwrap().ahead, 1);
    }

    #[test]
    fn options_parse_and_bound() {
        let r = DumpRequest::parse("5 10 30 d=40:120 what=uav,depth cap=512k budget=768").unwrap();
        assert_eq!(
            r.dispatches,
            Window {
                first: 40,
                count: 120
            }
        );
        assert_eq!(
            r.what,
            What {
                color: false,
                depth: true,
                uav: true,
                srv: false
            }
        );
        assert_eq!((r.cap, r.budget), (512 << 10, 768 << 20));
        let s = DumpRequest::parse("60 0 0 d=54:1 what=srv,uav").unwrap();
        assert!(s.what.srv && s.what.uav && !s.what.color && !s.what.depth);
        assert!(s.to_string().contains("what=uav,srv"), "{s}");
        assert_eq!(
            DumpRequest::parse("1 0 0 cap=1g").unwrap_err(),
            "bad token \"cap=1g\" (64k to 256m)"
        );
        for bad in [
            "",
            "1 2",
            "x 0 0",
            "1 -1 3",
            "1 0 4294967296",
            "100001 0 1",
            "1 0 1 d=3",
            "1 0 1 d=:4",
            "1 0 1 what=normals",
            "1 0 1 cap=4kk",
            "1 0 1 cap=63k",
            "1 0 1 budget=3g",
            "1 0 1 budget=15m",
            "1 0 1 budget=99999999999999g",
            "1 0 1 colour",
            "1 0 1 =",
        ] {
            assert!(DumpRequest::parse(bad).is_err(), "{bad:?} accepted");
        }
        assert!(DumpRequest::parse(&format!("1 0 1 {}", "x".repeat(300))).is_err());
        assert!(DumpRequest::parse("1 4294967295 4294967295").is_ok());
    }

    #[test]
    fn windows_never_overflow() {
        let w = Window {
            first: u32::MAX,
            count: u32::MAX,
        };
        assert!(w.contains(u32::MAX) && !w.contains(u32::MAX - 1));
        let w = Window { first: 3, count: 2 };
        assert!(!w.contains(2) && w.contains(3) && w.contains(4) && !w.contains(5));
        assert!(!Window::default().contains(0));
    }

    #[test]
    fn budget_fits_memory_and_the_gpu_working_set() {
        let mut r = DumpRequest::parse("1 0 1 budget=2g").unwrap();
        r.fit(8 << 30, 0);
        assert_eq!(r.budget, 1 << 30);
        r.fit(16 << 30, 1 << 30);
        assert_eq!(r.budget, 512 << 20, "half the GPU's free working set");
        r.fit(64 << 20, 1);
        assert_eq!(r.budget, MIN_BUDGET);
        let mut r = DumpRequest::parse("1 0 1 budget=100m").unwrap();
        r.fit(0, 0);
        assert_eq!(r.budget, 100 << 20);
        assert_eq!(
            r.to_string(),
            "passes 0+1 dispatches 0+0 what=color,depth,uav cap=65536k budget=100m"
        );
    }

    #[test]
    fn small_images_are_whole_large_ones_row_sampled() {
        // 1712x1108 RGBA16F: 15 MB, under the default cap
        let p = plan_image(1712 * 8, 1108, 1, DEFAULT_CAP);
        assert_eq!((p.sample, p.bytes), (Sample::Full, 1712 * 8 * 1108));
        // the 16384x16384 R32 page pool: 1 GiB, every 16th row under 64 MiB
        let p = plan_image(16384 * 4, 16384, 1, DEFAULT_CAP);
        assert_eq!(
            p.sample,
            Sample::Rows {
                step: 16,
                rows: 1024
            }
        );
        assert_eq!((p.bytes, p.full), (64 << 20, 1 << 30));
        // rows are capped at MAX_ROWS blits even when they are small
        let p = plan_image(64, 2 << 20, 1, DEFAULT_CAP);
        assert_eq!(
            p.sample,
            Sample::Rows {
                step: 512,
                rows: 4096
            }
        );
        // a row wider than the cap: one row
        let p = plan_image(256 << 10, 16384, 1, MIN_CAP);
        assert_eq!(
            p.sample,
            Sample::Rows {
                step: 16384,
                rows: 1
            }
        );
        assert_eq!(p.bytes, 256 << 10);
        // 3D: rows of every slice, one after another
        let p = plan_image(128 * 16, 128, 64, MIB);
        assert_eq!(
            p.sample,
            Sample::Rows {
                step: 16,
                rows: 512
            }
        );
        assert!(p.bytes <= MIB);
        for (row, rows, images, cap) in
            [(1u64, 1u64, 1u64, 1u64), (7, 3, 5, 64), (4096, 1, 1, 4095)]
        {
            let p = plan_image(row, rows, images, cap);
            if let Sample::Rows { step, rows: n } = p.sample {
                assert!((n - 1) * step < rows * images && n * step >= rows * images);
            }
        }
        assert_eq!(plan_image(16, 0, 4, 1).sample, Sample::Full);
    }

    #[test]
    fn large_buffers_take_spaced_chunks() {
        assert_eq!(plan_buffer(1000, MIB).sample, Sample::Full);
        let p = plan_buffer(256 << 20, 4 << 20);
        let Sample::Chunks { step, chunks } = p.sample else {
            panic!("{p:?}")
        };
        assert_eq!(chunks, 64);
        assert_eq!(step % 4, 0);
        assert!((chunks - 1) * step + CHUNK <= 256 << 20);
        assert_eq!(p.bytes, 4 << 20);
        let p = plan_buffer(MAX_CAP * 4, MAX_CAP);
        assert_eq!(
            p.sample,
            Sample::Chunks {
                step: ((MAX_CAP * 4 - CHUNK) / 1023) & !3,
                chunks: MAX_CHUNKS
            }
        );
        let p = plan_buffer(MIN_CAP + 4, MIN_CAP);
        assert_eq!(p.sample, Sample::Chunks { step: 0, chunks: 1 });
    }

    #[test]
    fn buffer_ranges_align_inside_the_buffer() {
        assert_eq!(align4(0, 16, 64), (0, 16));
        assert_eq!(align4(6, 5, 64), (4, 8));
        assert_eq!(align4(60, 100, 64), (60, 4));
        assert_eq!(align4(70, 4, 64), (64, 0));
        assert_eq!(align4(u64::MAX - 1, 8, 66), (64, 0));
        assert_eq!(align4(0, 3, 2), (0, 0));
    }

    #[test]
    fn budget_counts_pages_and_blits_and_refuses_overflow() {
        let mut b = Budget::new(64 << 10);
        assert!(b.take(1, 1));
        assert_eq!(b.used, PAGE);
        assert!(b.take(3 * PAGE, 1));
        assert!(!b.take(1, 1));
        assert!(!b.take(u64::MAX, 1));
        assert_eq!(b.used, 64 << 10);
        let mut b = Budget::new(1 << 30);
        assert!(b.take(PAGE, MAX_BLITS - 1));
        assert!(
            !b.take(PAGE, 2),
            "the frame's copy commands are bounded too"
        );
        assert!(b.take(PAGE, 1) && !b.take(PAGE, 1));
        assert_eq!(b.blits, MAX_BLITS);
    }

    #[test]
    fn names_hold_numbers_and_letters_only() {
        assert_eq!(
            file_name(Ev::Pass(12), "c0", "Rgba16Float", (1712, 1108, 1)),
            "p0012-c0-Rgba16Float-1712x1108.raw"
        );
        assert_eq!(
            file_name(Ev::Dispatch(40), "u3", "R32Float", (64, 64, 32)),
            "d00040-u3-R32Float-64x64x32.raw"
        );
        assert_eq!(
            file_name(Ev::Present, "c0", "Bgra8Unorm", (1712, 1108, 1)),
            "present-c0-Bgra8Unorm-1712x1108.raw"
        );
        assert_eq!((Ev::Present.kind(), Ev::Present.index()), ("present", 0));
        assert_eq!(
            buffer_name(Ev::Dispatch(7), "u1", None, 4096),
            "d00007-u1-buf-4096.raw"
        );
        assert_eq!(
            buffer_name(Ev::Dispatch(7), "u1", Some("R32Uint"), 64),
            "d00007-u1-bufR32Uint-64.raw"
        );
        assert_eq!(
            file_name(Ev::Pass(0), "../x", "a/b\0", (1, 1, 1)),
            "p0000-x-ab-1x1.raw"
        );
        let row = CaptureRow {
            seq: 3,
            ev: Ev::Pass(1),
            what: "depth",
            shape: "2d",
            format: "Depth32Float",
            dims: (8, 4, 1),
            plan: Some(plan_image(32, 4, 1, MIB)),
            file: "p0001-depth-Depth32Float-8x4.raw",
            status: "ok",
        };
        assert_eq!(
            row.to_string(),
            "3\tpass\t1\tdepth\t2d\tDepth32Float\t8\t4\t1\t128\t128\tfull\tp0001-depth-Depth32Float-8x4.raw\tok"
        );
        assert_eq!(
            CAPTURES_HEADER.split('\t').count(),
            row.to_string().split('\t').count()
        );
    }
}
