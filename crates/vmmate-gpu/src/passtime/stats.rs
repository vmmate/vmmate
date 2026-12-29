//! Pure half of VMMATE_GPU_PASS_TIMES (docs/designs/gpu-pass-times.md): turns resolved stage-boundary
//! timestamps of command buffers into per-second pass and shader tables and their passtime: lines. No
//! Metal types, so it is tested on Linux (tests/passtime.rs includes this file by path).
//!
//! Units: samples are GPU ticks; [Clock] converts them to nanoseconds. A sample of 0 or u64::MAX
//! (MTLCounterErrorValue) is missing: an encoder with no GPU work writes none.

use std::collections::HashMap;

/// Distinct shader pairs kept per pass; more set [PassIn::overflow].
pub const MAX_TAGS: usize = 8;
/// Pass keys and shaders kept per second; the rest go to the "other" rows.
pub const MAX_PASS_KEYS: usize = 1024;
pub const MAX_SHADERS: usize = 4096;

/// Encoder kinds (the letter in the lines).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Render,
    Compute,
    Blit,
}

impl Kind {
    pub fn letter(self) -> char {
        match self {
            Kind::Render => 'R',
            Kind::Compute => 'C',
            Kind::Blit => 'B',
        }
    }
}

/// A shader pair bound in a pass: (vertex, pixel) bytecode hashes for render passes, (compute, 0) for
/// compute passes; 0 is "none".
pub type Tag = (u64, u64);

/// One sampled encoder of a completed command buffer.
#[derive(Clone, Copy, Debug)]
pub struct PassIn<'a> {
    pub kind: Kind,
    /// Hash of the attachments (size, format, samples of each); 0 for compute and blit.
    pub sig: u64,
    /// First attachment's size and MTLPixelFormat, and the attachment count (render only).
    pub size: (u32, u32),
    pub format: u32,
    pub attachments: u8,
    pub tags: &'a [Tag],
    /// More than [MAX_TAGS] distinct pairs were bound.
    pub overflow: bool,
    /// Render: vertex start, vertex end, fragment start, fragment end. Compute and blit: start, end
    /// (the last two ignored).
    pub raw: [u64; 4],
}

/// Ticks of one encoder in ns: its whole span and the stages that were sampled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub start: f64,
    pub end: f64,
    pub vertex: Option<f64>,
    pub fragment: Option<f64>,
}

fn valid(t: u64) -> bool {
    t != 0 && t != u64::MAX
}

fn pair(a: u64, b: u64) -> Option<(u64, u64)> {
    (valid(a) && valid(b) && b >= a).then_some((a, b))
}

/// The encoder's span in ns after base (a GPU time at or before every valid sample; subtracted before
/// the conversion to f64, which is exact only to 2^53) (None: nothing sampled).
pub fn span(kind: Kind, raw: [u64; 4], base: u64, clock: &Clock) -> Option<Span> {
    let ns = |t: u64| clock.ns(t.saturating_sub(base));
    match kind {
        Kind::Render => {
            let v = pair(raw[0], raw[1]);
            let f = pair(raw[2], raw[3]);
            let start = v.map(|p| p.0).into_iter().chain(f.map(|p| p.0)).min()?;
            let end = v.map(|p| p.1).into_iter().chain(f.map(|p| p.1)).max()?;
            Some(Span {
                start: ns(start),
                end: ns(end),
                vertex: v.map(|(a, b)| ns(b) - ns(a)),
                fragment: f.map(|(a, b)| ns(b) - ns(a)),
            })
        }
        Kind::Compute | Kind::Blit => {
            let (a, b) = pair(raw[0], raw[1])?;
            Some(Span {
                start: ns(a),
                end: ns(b),
                vertex: None,
                fragment: None,
            })
        }
    }
}

/// Length of the union of the (start, end) spans in ns; sorts them in place.
pub fn union(spans: &mut [(f64, f64)]) -> f64 {
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut total = 0.0;
    let mut cur: Option<(f64, f64)> = None;
    for &(s, e) in spans.iter() {
        match cur {
            Some((cs, ce)) if s <= ce => cur = Some((cs, ce.max(e))),
            Some((cs, ce)) => {
                total += ce - cs;
                cur = Some((s, e));
            }
            None => cur = Some((s, e)),
        }
    }
    if let Some((cs, ce)) = cur {
        total += ce - cs;
    }
    total
}

/// GPU ticks to ns: Apple GPUs count ns (MoltenVK fixes timestampPeriod at 1), but the ratio is
/// measured against the host clock with sampleTimestamps:gpuTimestamp: rather than assumed.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    ns_per_tick: f64,
    last: Option<(u64, u64)>,
    calibrated: bool,
}

impl Default for Clock {
    fn default() -> Clock {
        Clock {
            ns_per_tick: 1.0,
            last: None,
            calibrated: false,
        }
    }
}

/// Shortest host interval a calibration step uses (shorter ones are too noisy).
pub const CALIBRATE_MIN_NS: u64 = 100_000_000;

impl Clock {
    /// Whether a measured ratio replaced the default of 1 ns per tick.
    pub fn calibrated(&self) -> bool {
        self.calibrated
    }

    pub fn ns_per_tick(&self) -> f64 {
        self.ns_per_tick
    }

    pub fn ns(&self, ticks: u64) -> f64 {
        ticks as f64 * self.ns_per_tick
    }

    /// One (host ns, GPU ticks) pair taken together. Two pairs at least [CALIBRATE_MIN_NS] apart set the
    /// ratio; a clock that went backwards or a ratio outside 1/100..100 restarts the measurement.
    pub fn sample(&mut self, host_ns: u64, gpu: u64) {
        let Some((h0, g0)) = self.last else {
            self.last = Some((host_ns, gpu));
            return;
        };
        if host_ns < h0 || gpu <= g0 {
            self.last = Some((host_ns, gpu));
            return;
        }
        let dh = host_ns - h0;
        if dh < CALIBRATE_MIN_NS {
            return;
        }
        let r = dh as f64 / (gpu - g0) as f64;
        if (0.01..=100.0).contains(&r) {
            self.ns_per_tick = r;
            self.calibrated = true;
        }
        self.last = Some((host_ns, gpu));
    }
}

/// What identifies "the same pass" across frames without a frame boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PassKey {
    pub kind: Kind,
    pub sig: u64,
    pub first: Tag,
}

/// The "other" row: keys past [MAX_PASS_KEYS].
pub const OTHER_KEY: PassKey = PassKey {
    kind: Kind::Render,
    sig: u64::MAX,
    first: (u64::MAX, u64::MAX),
};

#[derive(Clone, Debug, Default)]
pub struct PassStat {
    pub count: u64,
    pub ns: f64,
    pub vertex_ns: f64,
    pub fragment_ns: f64,
    /// The pass's own GPU work: vertex + fragment stage time for render passes, the span for
    /// compute and blit. [Self::ns] (the wall span) also holds time the pass waited while other
    /// passes ran, so rows rank by this.
    pub work_ns: f64,
    pub size: (u32, u32),
    pub format: u32,
    pub attachments: u8,
    /// Pixel (render) or compute shader hashes seen in this pass key, the first few in order.
    pub shaders: Vec<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShaderStat {
    /// Attributed fragment (pixel shaders) or encoder (compute shaders) ns.
    pub ns: f64,
    pub passes: u64,
    /// Some of its time came from a pass that bound other shaders of the same stage (split evenly).
    pub shared: bool,
    pub compute: bool,
}

/// Shader hashes listed per pass row.
pub const PASS_SHADERS: usize = 4;

/// One second of results.
#[derive(Default)]
pub struct Agg {
    pub cbs: u64,
    pub cb_ns: f64,
    pub busy_ns: f64,
    pub span_ns: f64,
    pub passes: u64,
    /// Encoders that wrote no timestamp: no GPU work in them (Apple writes none then; not an error).
    pub empty: u64,
    /// Encoders that got no sample slots (pool empty, buffer full), reported by the Metal side.
    pub dropped: u64,
    pub table: HashMap<PassKey, PassStat>,
    pub shaders: HashMap<u64, ShaderStat>,
    scratch: Vec<(f64, f64)>,
}

impl Agg {
    /// One completed command buffer: its GPU time (GPUEndTime - GPUStartTime, ns), its sampled
    /// encoders and the number of encoders that got no slots.
    pub fn add_cb(&mut self, cb_ns: f64, passes: &[PassIn<'_>], dropped: u64, clock: &Clock) {
        self.cbs += 1;
        self.cb_ns += cb_ns.max(0.0);
        self.dropped += dropped;
        let mut spans = std::mem::take(&mut self.scratch);
        spans.clear();
        let base = passes
            .iter()
            .flat_map(|p| p.raw)
            .filter(|&t| valid(t))
            .min()
            .unwrap_or(0);
        for p in passes {
            let Some(s) = span(p.kind, p.raw, base, clock) else {
                self.empty += 1;
                continue;
            };
            self.passes += 1;
            let ns = s.end - s.start;
            self.span_ns += ns;
            spans.push((s.start, s.end));
            self.add_pass(p, &s, ns);
        }
        self.busy_ns += union(&mut spans);
        self.scratch = spans;
    }

    fn add_pass(&mut self, p: &PassIn<'_>, s: &Span, ns: f64) {
        let mut key = PassKey {
            kind: p.kind,
            sig: p.sig,
            first: p.tags.first().copied().unwrap_or((0, 0)),
        };
        if !self.table.contains_key(&key) && self.table.len() >= MAX_PASS_KEYS {
            key = OTHER_KEY;
        }
        let e = self.table.entry(key).or_default();
        e.count += 1;
        e.ns += ns;
        e.vertex_ns += s.vertex.unwrap_or(0.0);
        e.fragment_ns += s.fragment.unwrap_or(0.0);
        e.work_ns += match p.kind {
            Kind::Render => s.vertex.unwrap_or(0.0) + s.fragment.unwrap_or(0.0),
            Kind::Compute | Kind::Blit => ns,
        };
        e.size = p.size;
        e.format = p.format;
        e.attachments = p.attachments;
        let compute = p.kind == Kind::Compute;
        // distinct shaders of the stage being timed: pixel shaders' fragment time, kernels' encoder time
        let mut distinct = [0u64; MAX_TAGS];
        let mut n = 0;
        for &(a, b) in p.tags.iter().take(MAX_TAGS) {
            let h = if compute { a } else { b };
            if h != 0 && !distinct[..n].contains(&h) {
                distinct[n] = h;
                n += 1;
            }
        }
        for &h in &distinct[..n] {
            if e.shaders.len() < PASS_SHADERS && !e.shaders.contains(&h) {
                e.shaders.push(h);
            }
        }
        let timed = match p.kind {
            Kind::Render => s.fragment,
            Kind::Compute => Some(ns),
            Kind::Blit => None,
        };
        let Some(timed) = timed else { return };
        if n == 0 {
            return;
        }
        let share = timed / n as f64;
        let shared = n > 1 || p.overflow;
        for &h in &distinct[..n] {
            if !self.shaders.contains_key(&h) && self.shaders.len() >= MAX_SHADERS {
                continue;
            }
            let st = self.shaders.entry(h).or_default();
            st.ns += share;
            st.passes += 1;
            st.shared |= shared;
            st.compute = compute;
        }
    }

    /// The passtime: lines for this many seconds of results, the top passes (by their own stage work,
    /// work_ms; ms is the wall span and gap_ms the part of it spent waiting) and shaders by GPU time,
    /// then clears the tables (capacity kept). Ties rank by key so the order is stable.
    pub fn report(&mut self, secs: f64, top: usize, clock: &Clock) -> Vec<String> {
        let ms = |ns: f64| ns / 1e6;
        let mut out = vec![format!(
            "passtime: sec={:.2} cbs={} cb_ms={:.3} busy_ms={:.3} span_ms={:.3} passes={} empty={} dropped={} ns_per_tick={:.4}",
            secs,
            self.cbs,
            ms(self.cb_ns),
            ms(self.busy_ns),
            ms(self.span_ns),
            self.passes,
            self.empty,
            self.dropped,
            clock.ns_per_tick()
        )];
        if self.passes == 0 && self.empty > 0 {
            out.push(format!(
                "passtime: no samples ({} encoders, none with a timestamp: no GPU work, or the counters write nothing)",
                self.empty
            ));
        }
        let mut rows: Vec<(&PassKey, &PassStat)> = self.table.iter().collect();
        rows.sort_by(|a, b| {
            b.1.work_ns
                .total_cmp(&a.1.work_ns)
                .then_with(|| pass_id(a.0).cmp(&pass_id(b.0)))
        });
        for (i, (k, s)) in rows.iter().take(top).enumerate() {
            let shaders: Vec<String> = s.shaders.iter().map(|h| format!("{h:016x}")).collect();
            out.push(format!(
                "passtime: pass rank={} kind={} key={:016x} n={} ms={:.3} vs_ms={:.3} fs_ms={:.3} work_ms={:.3} gap_ms={:.3} size={}x{} fmt={} atts={} shaders={}{}",
                i + 1,
                k.kind.letter(),
                pass_id(k),
                s.count,
                ms(s.ns),
                ms(s.vertex_ns),
                ms(s.fragment_ns),
                ms(s.work_ns),
                ms((s.ns - s.work_ns).max(0.0)),
                s.size.0,
                s.size.1,
                s.format,
                s.attachments,
                if shaders.is_empty() {
                    "-".to_string()
                } else {
                    shaders.join(",")
                },
                if **k == OTHER_KEY { " other=1" } else { "" }
            ));
        }
        let mut sh: Vec<(&u64, &ShaderStat)> = self.shaders.iter().collect();
        sh.sort_by(|a, b| b.1.ns.total_cmp(&a.1.ns).then_with(|| a.0.cmp(b.0)));
        for (i, (h, s)) in sh.iter().take(top).enumerate() {
            out.push(format!(
                "passtime: shader rank={} stage={} hash={:016x} ms={:.3} passes={} shared={}",
                i + 1,
                if s.compute { "cs" } else { "ps" },
                h,
                ms(s.ns),
                s.passes,
                u8::from(s.shared)
            ));
        }
        self.clear();
        out
    }

    fn clear(&mut self) {
        self.cbs = 0;
        self.cb_ns = 0.0;
        self.busy_ns = 0.0;
        self.span_ns = 0.0;
        self.passes = 0;
        self.empty = 0;
        self.dropped = 0;
        self.table.clear();
        self.shaders.clear();
    }
}

fn fnv(h: u64, v: u64) -> u64 {
    v.to_le_bytes()
        .iter()
        .fold(h, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3))
}

const FNV_SEED: u64 = 0xcbf2_9ce4_8422_2325;

/// A short stable id of a pass key (FNV-1a 64 of its fields), the key= of a pass line.
pub fn pass_id(k: &PassKey) -> u64 {
    [k.kind as u64, k.sig, k.first.0, k.first.1]
        .into_iter()
        .fold(FNV_SEED, fnv)
}
