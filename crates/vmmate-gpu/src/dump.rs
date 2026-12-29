//! Frame dump for debugging rendering (opt-in, see [`crate::Executor::set_dump`] and
//! docs/designs/d3d12-ue3-pass-readback.md): for one frame, the outputs of a window of
//! render passes (colour attachments, the depth attachment and its stencil, the pixel
//! shader's UAVs written in the pass) and of a window of compute dispatches (every UAV the
//! dispatch's shader declares), copied by the GPU when each event ends (later work may
//! overwrite them) into shared buffers, and written at that frame's Present below the prefix
//! (`guestfs`: never through a link) into `drive_c/vmmate/dump/<folder>/`:
//!
//! - `p0012-c0-Rgba16Float-1712x1108.raw`, `p0012-depth-…`, `p0012-stencil-…`,
//!   `p0012-u3-…`, `d00040-u0-R32Float-64x64x32.raw`, `d00040-u1-buf-65536.raw`: rows
//!   tightly packed, 3D slices and array images one after another (a row-sampled capture:
//!   only its rows, `captures.tsv` says which);
//! - `events.tsv`: every pass and dispatch of the frame with its signature (pairing two
//!   runs: `scripts/gpudump.py diff`); `captures.tsv`: every capture or skip and why;
//!   `commands.txt`: every command of the frame (Debug form, capped), each event marked by an
//!   `EVENT` line; `DONE` last.
//!
//! A capture over the request's cap is row-sampled, one that would pass the frame budget is
//! skipped; both are logged. Not captured (named in `captures.tsv`): UAVs written through
//! descriptor-heap records (DXIL bindless), compressed and multisampled resources.

mod plan;

pub use plan::DumpRequest;

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use vmmate_metal::{Aspect, Buffer, CommandBuffer, Device, PixelFormat, Texture, TextureType};

use crate::bind::UavBind;
use plan::{Budget, CaptureRow, Ev, Plan, Sample};

/// Bytes of the command log of the dumped frame.
const LOG_CAP: usize = 32 << 20;
/// Skip / sampling lines on stderr per dump (the rest are in `captures.tsv`).
const NOTE_LINES: u32 = 32;
/// Pixel-shader UAV bindings remembered per pass.
const PASS_UAVS: usize = 64;
/// Bytes per write when a capture goes to its file.
const WRITE_CHUNK: usize = 4 << 20;

struct Pending {
    name: String,
    buf: Buffer,
    /// A blit failed after others were encoded: kept until the GPU is done, never written.
    ok: bool,
}

/// What a capture copies from a texture.
#[derive(Clone, Copy)]
struct Image {
    /// Bytes per row, rows per image, images (3D slices or array layers).
    row: u64,
    rows: u32,
    images: u32,
    is_3d: bool,
    aspect: Option<Aspect>,
}

/// A dispatch's inputs ([`plan::What::srv`]): the shader resource views it declares and
/// the constant buffers it reads, as bound when it was encoded.
pub(crate) struct Inputs {
    pub srvs: Vec<(u8, Option<Arc<Texture>>)>,
    pub cbs: Vec<(u8, CbIn)>,
}

/// One constant buffer slot of a dispatch: a range of a buffer (copied by the GPU in order,
/// after the dispatch), inline bytes (copied now), or nothing bound.
pub(crate) enum CbIn {
    Buffer(Arc<crate::bind::Buf>, u64, u64),
    Bytes(Vec<u8>),
    Unbound,
}

/// One pass's outputs, as `Cmd::EndPass` sees them.
pub(crate) struct PassOut<'a> {
    pub targets: &'a [Option<Arc<Texture>>],
    pub depth: Option<&'a Arc<Texture>>,
    pub width: u32,
    pub height: u32,
}

pub(crate) struct Dump {
    /// The Wine prefix and the folder below it the files go to.
    prefix: PathBuf,
    parts: Vec<String>,
    req: DumpRequest,
    /// Frame (0-based Present count) to dump.
    frame: u64,
    cur_frame: u64,
    cur_pass: u32,
    cur_dispatch: u32,
    seq: u32,
    pending: Vec<Pending>,
    budget: Budget,
    /// Every command of the dumped frame (Debug form, truncated), with errors.
    log: Vec<String>,
    log_bytes: usize,
    events: Vec<String>,
    captures: Vec<String>,
    notes: u32,
    /// UAVs the current pass's draws wrote (slot, binding), and whether a draw wrote
    /// through descriptor-heap records.
    pass_uavs: Vec<(u8, UavBind)>,
    pass_heap_uavs: bool,
}

fn format_name(f: PixelFormat) -> String {
    format!("{f:?}")
}

fn shape(t: &Texture) -> &'static str {
    match t.texture_type() {
        TextureType::D3 => "3d",
        TextureType::Cube => "cube",
        TextureType::CubeArray => "cubearray",
        TextureType::D2Array => "array",
        TextureType::TextureBuffer => "texbuf",
        TextureType::D2Multisample => "msaa",
        TextureType::D2 => "2d",
    }
}

fn same_uav(a: &UavBind, b: &UavBind) -> bool {
    match (&a.texture, &b.texture, &a.words, &b.words) {
        (Some(x), Some(y), _, _) => Arc::ptr_eq(x, y),
        (None, None, Some((x, xo, xs)), Some((y, yo, ys))) => {
            Arc::ptr_eq(x, y) && xo == yo && xs == ys
        }
        _ => false,
    }
}

/// A UAV's shape for an event signature: `<fmt>:<w>x<h>x<d>`, `buf<fmt>:<bytes>` (a texture
/// buffer) or `buf:<bytes>` (raw or structured; the executor does not keep a structure's
/// stride, so the view's size stands for it).
fn uav_sig(u: &UavBind) -> String {
    match (&u.texture, &u.words) {
        (Some(t), _) if t.texture_type() == TextureType::TextureBuffer => match t.buffer_source() {
            Some((_, _, len)) => format!("buf{:?}:{len}", t.format()),
            None => format!("buf{:?}", t.format()),
        },
        (Some(t), _) => {
            let (w, h, d) = t.level_extent(0);
            format!("{:?}:{w}x{h}x{}", t.format(), d.max(t.slices()))
        }
        (None, Some((_, _, size))) => format!("buf:{size}"),
        (None, None) => "-".into(),
    }
}

impl Dump {
    /// `now`: the current Present count (frames are numbered by it). The files go to
    /// `prefix`/`parts` (each component opened without following links). `gpu_room`: the
    /// device's free working set (bytes; 0: unknown), which bounds the budget with the RAM.
    pub(crate) fn new(
        prefix: PathBuf,
        parts: Vec<String>,
        frame: u64,
        mut req: DumpRequest,
        now: u64,
        gpu_room: u64,
    ) -> Dump {
        req.fit(host_memory(), gpu_room);
        Dump {
            prefix,
            parts,
            budget: Budget::new(req.budget),
            req,
            frame,
            cur_frame: now,
            cur_pass: 0,
            cur_dispatch: 0,
            seq: 0,
            pending: Vec::new(),
            log: Vec::new(),
            log_bytes: 0,
            events: Vec::new(),
            captures: Vec::new(),
            notes: 0,
            pass_uavs: Vec::new(),
            pass_heap_uavs: false,
        }
    }

    /// Whether commands are being traced (the dumped frame).
    pub(crate) fn tracing(&self) -> bool {
        self.cur_frame == self.frame
    }

    pub(crate) fn trace(&mut self, mut line: String) {
        if self.log_bytes >= LOG_CAP {
            return;
        }
        let mut end = line.len().min(4000);
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        let line = format!("[p{} d{}] {line}", self.cur_pass, self.cur_dispatch);
        self.log_bytes += line.len() + 1;
        if self.log_bytes >= LOG_CAP {
            self.log.push(format!("LOG TRUNCATED at {LOG_CAP} bytes"));
        } else {
            self.log.push(line);
        }
    }

    fn note(&mut self, line: String) {
        self.notes += 1;
        if self.notes <= NOTE_LINES {
            eprintln!("winemagic gpu: dump frame {}: {line}", self.frame);
        }
    }

    /// A draw of the current pass wrote these pixel-shader UAVs (the dumped frame only).
    pub(crate) fn note_pass_uav(&mut self, slot: u8, u: &UavBind) {
        if self.pass_uavs.len() < PASS_UAVS
            && !self
                .pass_uavs
                .iter()
                .any(|(s, b)| *s == slot && same_uav(b, u))
        {
            self.pass_uavs.push((slot, u.clone()));
        }
    }

    pub(crate) fn note_pass_heap_uavs(&mut self) {
        self.pass_heap_uavs = true;
    }

    fn event(&mut self, ev: Ev, sig: &str, info: &str, captured: bool) -> u32 {
        let seq = self.seq;
        self.seq += 1;
        self.events.push(format!(
            "{seq}\t{}\t{}\t{}\t{sig}\t{}\t{info}",
            ev.kind(),
            ev.index(),
            self.cur_pass,
            u8::from(captured)
        ));
        self.trace(format!(
            "EVENT {} {} seq={seq} {sig} {info}",
            ev.kind(),
            ev.index()
        ));
        seq
    }

    fn row(&mut self, row: CaptureRow<'_>) {
        if row.status != "ok" || row.plan.is_some_and(|p| p.sample != Sample::Full) {
            self.note(format!(
                "{} {} {}: {} {}x{}x{} {}: {}",
                row.ev.kind(),
                row.ev.index(),
                row.what,
                row.format,
                row.dims.0,
                row.dims.1,
                row.dims.2,
                row.plan.map_or_else(
                    || "-".to_string(),
                    |p| format!("{} of {} bytes ({})", p.bytes, p.full, p.sample)
                ),
                row.status
            ));
        }
        self.captures.push(row.to_string());
    }

    fn skip(&mut self, seq: u32, ev: Ev, what: &str, shape: &str, format: &str, status: &str) {
        self.row(CaptureRow {
            seq,
            ev,
            what,
            shape,
            format,
            dims: (0, 0, 0),
            plan: None,
            file: "",
            status,
        });
    }

    /// A shared buffer of `plan.bytes` within the budget, or the reason there is none.
    fn alloc(&mut self, dev: &Device, plan: &Plan, blits: u64) -> Result<Buffer, &'static str> {
        if plan.bytes == 0 {
            return Err("skip:empty");
        }
        if !self.budget.take(plan.bytes, blits) {
            return Err("skip:budget");
        }
        dev.new_buffer(plan.bytes as usize)
            .map_err(|_| "skip:alloc")
    }

    /// A pass ends: its event row; its outputs when it is in the pass window.
    pub(crate) fn end_pass(&mut self, dev: &Device, cb: &mut CommandBuffer, p: PassOut<'_>) {
        let pass = self.cur_pass;
        let uavs = std::mem::take(&mut self.pass_uavs);
        let heap = std::mem::replace(&mut self.pass_heap_uavs, false);
        if !self.tracing() {
            self.cur_pass += 1;
            return;
        }
        let ev = Ev::Pass(pass);
        let colors: Vec<String> = p
            .targets
            .iter()
            .map(|t| {
                t.as_ref()
                    .map_or_else(|| "-".into(), |t| format_name(t.format()))
            })
            .collect();
        let sig = format!(
            "{}x{} c={} ds={} u={}{}",
            p.width,
            p.height,
            if colors.is_empty() {
                "-".into()
            } else {
                colors.join(",")
            },
            p.depth
                .map_or_else(|| "-".into(), |t| format_name(t.format())),
            uavs.iter()
                .map(|(_, u)| uav_sig(u))
                .collect::<Vec<_>>()
                .join(","),
            if heap { "+heap" } else { "" }
        );
        let capture = self.req.passes.contains(pass);
        let seq = self.event(ev, &sig, "", capture);
        if capture {
            if self.req.what.color {
                for (i, t) in p.targets.iter().enumerate() {
                    if let Some(t) = t {
                        self.texture(dev, cb, seq, ev, &format!("c{i}"), t);
                    }
                }
            }
            if self.req.what.depth
                && let Some(t) = p.depth
            {
                if t.format() == PixelFormat::Depth32FloatStencil8 {
                    self.image(dev, cb, seq, ev, "depth", t, Some(Aspect::Depth));
                    self.image(dev, cb, seq, ev, "stencil", t, Some(Aspect::Stencil));
                } else {
                    self.texture(dev, cb, seq, ev, "depth", t);
                }
            }
            if self.req.what.uav {
                // a slot rebound within the pass: u3, then u3.1, ... (one file each)
                let mut seen = [0u32; crate::bind::UAV_SLOTS];
                for (slot, u) in &uavs {
                    let n = &mut seen[usize::from(*slot) % crate::bind::UAV_SLOTS];
                    let what = match *n {
                        0 => format!("u{slot}"),
                        k => format!("u{slot}.{k}"),
                    };
                    *n += 1;
                    self.uav(dev, cb, seq, ev, &what, u);
                }
                if heap {
                    self.skip(seq, ev, "heap", "-", "-", "skip:heap-records");
                }
            }
        }
        self.cur_pass += 1;
    }

    /// Whether the next dispatch is captured (the caller then ends the compute encoder by
    /// giving [`Dump::dispatch`] the command buffer).
    pub(crate) fn dispatch_captures(&self) -> bool {
        self.tracing() && self.req.dispatches.contains(self.cur_dispatch)
    }

    /// Whether the next dispatch's inputs are captured too (`what=srv`; the caller then
    /// gathers [`Inputs`]).
    pub(crate) fn dispatch_inputs(&self) -> bool {
        self.dispatch_captures() && self.req.what.srv
    }

    /// A compute dispatch was encoded (the dumped frame only): its event row; its UAVs
    /// when `cb` is given ([`Dump::dispatch_captures`]), and its inputs when given
    /// ([`Dump::dispatch_inputs`]).
    #[allow(
        clippy::too_many_arguments,
        reason = "one call site (compute.rs dump_dispatch) hands over the dispatch as encoded"
    )]
    pub(crate) fn dispatch(
        &mut self,
        dev: &Device,
        cb: Option<&mut CommandBuffer>,
        shader: u64,
        groups: Option<(u32, u32, u32)>,
        uavs: &[(u8, UavBind)],
        heap: bool,
        inputs: Option<Inputs>,
    ) {
        let ev = Ev::Dispatch(self.cur_dispatch);
        // (the shader hash differs between the faces, DXBC against DXIL: the diff pairs
        // those dispatches by the rest, the thread groups and the UAVs' shapes and sizes)
        let sig = format!(
            "cs={shader:016x} g={} u={}{}",
            groups.map_or_else(|| "indirect".into(), |(x, y, z)| format!("{x}x{y}x{z}")),
            uavs.iter()
                .map(|(n, u)| format!("{n}:{}", uav_sig(u)))
                .collect::<Vec<_>>()
                .join(","),
            if heap { "+heap" } else { "" }
        );
        let seq = self.event(ev, &sig, "", cb.is_some());
        if let Some(cb) = cb {
            for (slot, u) in uavs {
                self.uav(dev, cb, seq, ev, &format!("u{slot}"), u);
            }
            if heap {
                self.skip(seq, ev, "heap", "-", "-", "skip:heap-records");
            }
            // (read-only to the dispatch, so their contents after it are what it read,
            // unless a UAV of the same dispatch aliases one)
            if let Some(inputs) = inputs {
                for (slot, t) in &inputs.srvs {
                    let what = format!("t{slot}");
                    match t {
                        Some(t) if t.texture_type() == TextureType::TextureBuffer => {
                            match t.buffer_source() {
                                Some((b, off, len)) => {
                                    let f = format_name(t.format());
                                    self.buffer(
                                        dev,
                                        cb,
                                        seq,
                                        ev,
                                        &what,
                                        b,
                                        off as u64,
                                        len as u64,
                                        Some(&f),
                                    );
                                }
                                None => self.skip(seq, ev, &what, "texbuf", "-", "skip:no-buffer"),
                            }
                        }
                        Some(t) => self.texture(dev, cb, seq, ev, &what, t),
                        None => self.skip(seq, ev, &what, "-", "-", "skip:unbound"),
                    }
                }
                for (slot, c) in &inputs.cbs {
                    let what = format!("cb{slot}");
                    match c {
                        CbIn::Buffer(b, off, len) => {
                            self.buffer(dev, cb, seq, ev, &what, &b.buffer, *off, *len, None)
                        }
                        CbIn::Bytes(bytes) => self.bytes(dev, seq, ev, &what, bytes),
                        CbIn::Unbound => self.skip(seq, ev, &what, "-", "-", "skip:unbound"),
                    }
                }
            }
        }
        self.cur_dispatch += 1;
    }

    /// Inline bytes (a constant buffer set with SetConstantBytes): copied now, written with
    /// the GPU captures.
    fn bytes(&mut self, dev: &Device, seq: u32, ev: Ev, what: &str, bytes: &[u8]) {
        let len = bytes.len() as u64 & !3;
        let plan = plan::plan_buffer(len, self.req.cap);
        let name = plan::buffer_name(ev, what, None, len);
        let status = match self.alloc(dev, &plan, 0) {
            Ok(buf) if plan.sample == Sample::Full => {
                let ok = buf.write(0, &bytes[..len as usize]).is_ok();
                self.pending.push(Pending {
                    name: name.clone(),
                    buf,
                    ok,
                });
                if ok { "ok" } else { "skip:write" }.to_string()
            }
            Ok(_) => "skip:bytes-over-cap".to_string(),
            Err(s) => s.to_string(),
        };
        let file = if status == "ok" { name.as_str() } else { "" };
        self.row(CaptureRow {
            seq,
            ev,
            what,
            shape: "buffer",
            format: "-",
            dims: (len as u32, 1, 1),
            plan: Some(plan),
            file,
            status: &status,
        });
    }

    fn uav(
        &mut self,
        dev: &Device,
        cb: &mut CommandBuffer,
        seq: u32,
        ev: Ev,
        what: &str,
        u: &UavBind,
    ) {
        match (&u.texture, &u.words) {
            (Some(t), _) if t.texture_type() == TextureType::TextureBuffer => {
                match t.buffer_source() {
                    Some((b, off, len)) => {
                        let f = format_name(t.format());
                        self.buffer(dev, cb, seq, ev, what, b, off as u64, len as u64, Some(&f));
                    }
                    None => self.skip(seq, ev, what, "texbuf", "-", "skip:no-buffer"),
                }
            }
            (Some(t), _) => self.texture(dev, cb, seq, ev, what, t),
            (None, Some((b, off, size))) => {
                self.buffer(dev, cb, seq, ev, what, &b.buffer, *off, *size, None);
            }
            (None, None) => self.skip(seq, ev, what, "-", "-", "skip:unbound"),
        }
    }

    fn texture(
        &mut self,
        dev: &Device,
        cb: &mut CommandBuffer,
        seq: u32,
        ev: Ev,
        what: &str,
        t: &Texture,
    ) {
        self.image(dev, cb, seq, ev, what, t, None);
    }

    /// Level 0 of `t` (every slice or array image), or one aspect of a depth + stencil
    /// texture.
    #[allow(
        clippy::too_many_arguments,
        reason = "one capture's identity and source"
    )]
    fn image(
        &mut self,
        dev: &Device,
        cb: &mut CommandBuffer,
        seq: u32,
        ev: Ev,
        what: &str,
        t: &Texture,
        aspect: Option<Aspect>,
    ) {
        let f = t.format();
        let fname = match aspect {
            Some(Aspect::Depth) => "Depth32Float".to_string(),
            Some(Aspect::Stencil) => "Stencil8".to_string(),
            None => format_name(f),
        };
        let sh = shape(t);
        if f.is_compressed() {
            return self.skip(seq, ev, what, sh, &fname, "skip:compressed");
        }
        if t.samples() > 1 {
            return self.skip(seq, ev, what, sh, &fname, "skip:msaa");
        }
        let (w, h, d) = t.level_extent(0);
        let is_3d = t.texture_type() == TextureType::D3;
        let images = if is_3d { d } else { t.slices().max(1) };
        let bpp = match aspect {
            Some(Aspect::Depth) => 4,
            Some(Aspect::Stencil) => 1,
            None => f.bytes_per_pixel() as u64,
        };
        let im = Image {
            row: u64::from(w) * bpp,
            rows: h,
            images,
            is_3d,
            aspect,
        };
        let plan = plan::plan_image(im.row, u64::from(h), u64::from(images), self.req.cap);
        let dims = (w, h, images);
        // depth and stencil are copied whole only (partial-region depth/stencil blits are
        // not relied on)
        if (aspect.is_some() || f.is_depth()) && plan.sample != Sample::Full {
            return self.row(CaptureRow {
                seq,
                ev,
                what,
                shape: sh,
                format: &fname,
                dims,
                plan: Some(plan),
                file: "",
                status: "skip:depth-over-cap",
            });
        }
        let blits = match plan.sample {
            Sample::Rows { rows, .. } => rows,
            _ if is_3d => 1,
            _ => u64::from(images),
        };
        let name = plan::file_name(ev, what, &fname, dims);
        let status = match self.alloc(dev, &plan, blits) {
            Ok(buf) => {
                let ok = encode_image(cb, t, &im, &plan, &buf, w);
                let status = match &ok {
                    Ok(()) => "ok".to_string(),
                    Err(e) => format!("skip:blit:{}", e.replace(['\t', '\n'], " ")),
                };
                self.pending.push(Pending {
                    name: name.clone(),
                    buf,
                    ok: ok.is_ok(),
                });
                status
            }
            Err(s) => s.to_string(),
        };
        let file = if status == "ok" { name.as_str() } else { "" };
        self.row(CaptureRow {
            seq,
            ev,
            what,
            shape: sh,
            format: &fname,
            dims,
            plan: Some(plan),
            file,
            status: &status,
        });
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "one capture's identity and source"
    )]
    fn buffer(
        &mut self,
        dev: &Device,
        cb: &mut CommandBuffer,
        seq: u32,
        ev: Ev,
        what: &str,
        src: &Buffer,
        offset: u64,
        len: u64,
        typed: Option<&str>,
    ) {
        let (start, len) = plan::align4(offset, len, src.len() as u64);
        let plan = plan::plan_buffer(len, self.req.cap);
        let name = plan::buffer_name(ev, what, typed, len);
        let fname = typed.unwrap_or("-");
        let blits = match plan.sample {
            Sample::Chunks { chunks, .. } => chunks,
            _ => 1,
        };
        let status = match self.alloc(dev, &plan, blits) {
            Ok(buf) => {
                let blit = cb.blit();
                let r = match plan.sample {
                    Sample::Chunks { step, chunks } => (0..chunks).try_for_each(|i| {
                        blit.copy_buffer(
                            src,
                            (start + i * step) as usize,
                            &buf,
                            (i * plan::CHUNK) as usize,
                            plan::CHUNK as usize,
                        )
                    }),
                    _ => blit.copy_buffer(src, start as usize, &buf, 0, len as usize),
                };
                let status = match &r {
                    Ok(()) => "ok".to_string(),
                    Err(e) => format!("skip:blit:{}", e.replace(['\t', '\n'], " ")),
                };
                self.pending.push(Pending {
                    name: name.clone(),
                    buf,
                    ok: r.is_ok(),
                });
                status
            }
            Err(s) => s.to_string(),
        };
        let file = if status == "ok" { name.as_str() } else { "" };
        self.row(CaptureRow {
            seq,
            ev,
            what,
            shape: "buffer",
            format: fname,
            dims: (len.min(u64::from(u32::MAX)) as u32, 1, 1),
            plan: Some(plan),
            file,
            status: &status,
        });
    }

    /// The dumped frame's presented image, captured whatever the windows (the diff's final
    /// image: it shows whether the armed frame still renders as the game showed it).
    pub(crate) fn present_texture(&mut self, dev: &Device, cb: &mut CommandBuffer, t: &Texture) {
        let (w, h, _) = t.level_extent(0);
        let sig = format!("{w}x{h} c={}", format_name(t.format()));
        let seq = self.event(Ev::Present, &sig, "", true);
        self.texture(dev, cb, seq, Ev::Present, "c0", t);
    }

    /// Whether the frame being presented is the dumped one (the caller then waits for the
    /// GPU and calls [`Dump::present`]).
    pub(crate) fn presenting_dumped_frame(&self) -> bool {
        self.cur_frame == self.frame
    }

    /// At every Present (after the GPU went idle when this is the dumped frame): writes the
    /// dump and returns true (done: the caller drops it), or moves to the next frame.
    pub(crate) fn present(&mut self) -> bool {
        if self.cur_frame != self.frame {
            self.cur_frame += 1;
            self.cur_pass = 0;
            self.cur_dispatch = 0;
            self.pass_uavs.clear();
            self.pass_heap_uavs = false;
            return false;
        }
        self.write();
        true
    }

    fn write(&mut self) {
        // the folder must be new: one left by an earlier run (a reused name) keeps its own
        // DONE, which a collector would take for this dump's
        let parts: Vec<&str> = self.parts.iter().map(String::as_str).collect();
        let Some((leaf, up)) = parts.split_last() else {
            return;
        };
        let dir = crate::guestfs::open_dir(&self.prefix, up, true)
            .and_then(|d| crate::guestfs::make_dir_new(&d, leaf));
        let Some(dir) = dir else {
            eprintln!(
                "winemagic gpu: frame {} not dumped: {}/{} exists already, cannot be made or is a link",
                self.frame,
                self.prefix.display(),
                self.parts.join("/")
            );
            return;
        };
        let mut chunk = vec![0u8; WRITE_CHUNK];
        let (mut files, mut bytes, mut failed) = (0u64, 0u64, 0u64);
        for p in self.pending.drain(..).filter(|p| p.ok) {
            let Some(mut f) = crate::guestfs::create_new(&dir, &p.name) else {
                failed += 1;
                continue;
            };
            let len = p.buf.len();
            let mut off = 0;
            let mut good = true;
            while off < len && good {
                let n = (len - off).min(WRITE_CHUNK);
                good = p.buf.read(off, &mut chunk[..n]).is_ok() && f.write_all(&chunk[..n]).is_ok();
                off += n;
            }
            if good {
                files += 1;
                bytes += len as u64;
            } else {
                failed += 1;
            }
        }
        let text = |head: &str, rows: &[String]| {
            let mut s = String::with_capacity(rows.iter().map(|r| r.len() + 1).sum::<usize>() + 80);
            s.push_str(head);
            s.push('\n');
            for r in rows {
                s.push_str(r);
                s.push('\n');
            }
            s
        };
        let meta = [
            ("events.tsv", text(plan::EVENTS_HEADER, &self.events)),
            ("captures.tsv", text(plan::CAPTURES_HEADER, &self.captures)),
            ("commands.txt", text("", &self.log)),
        ];
        for (name, body) in &meta {
            if !crate::guestfs::create_new(&dir, name)
                .is_some_and(|mut f| f.write_all(body.as_bytes()).is_ok())
            {
                failed += 1;
            }
        }
        let skipped = self
            .captures
            .iter()
            .filter(|r| !r.ends_with("\tok"))
            .count();
        let done = format!(
            "frame {}\nrequest {}\nevents {}\ncaptures {}\nskipped {skipped}\nfiles {files}\nbytes {bytes}\nfailed {failed}\n",
            self.frame,
            self.req,
            self.events.len(),
            self.captures.len()
        );
        if let Some(mut f) = crate::guestfs::create_new(&dir, "DONE") {
            let _ = f.write_all(done.as_bytes());
        }
        eprintln!(
            "winemagic gpu: frame {} dumped to {}/{}: {} events, {files} files, {bytes} bytes, {skipped} skipped or sampled-out, {failed} failed",
            self.frame,
            self.prefix.display(),
            self.parts.join("/"),
            self.events.len()
        );
        if self.notes > NOTE_LINES {
            eprintln!(
                "winemagic gpu: dump frame {}: {} more skip/sampling lines in captures.tsv",
                self.frame,
                self.notes - NOTE_LINES
            );
        }
        self.log.clear();
        self.events.clear();
        self.captures.clear();
    }
}

/// The frame-dump request `<prefix>/drive_c/vmmate/gpu-dump` (a regular file of at most
/// 4 KiB, read without following links or blocking on a FIFO): its modification time
/// (seconds, nanoseconds) and text. None as well when its modification time is still
/// `seen`: an unchanged request is only stat'ed, never read again.
pub fn read_request(
    prefix: &std::path::Path,
    seen: Option<(i64, i64)>,
) -> Option<((i64, i64), String)> {
    let dir = crate::guestfs::open_dir(prefix, &["drive_c", "vmmate"], false)?;
    if let Some(seen) = seen
        && crate::guestfs::stamp(&dir, "gpu-dump")? == seen
    {
        return None;
    }
    let (stamp, bytes) = crate::guestfs::read_regular(&dir, "gpu-dump", 4096)?;
    Some((stamp, String::from_utf8_lossy(&bytes).into_owned()))
}

/// Removes the request a written (or dropped) dump answered, if it was not rewritten since
/// (`stamp` from [`read_request`]): a later launch of the same prefix is not armed by it.
pub fn remove_request(prefix: &std::path::Path, stamp: (i64, i64)) -> bool {
    crate::guestfs::open_dir(prefix, &["drive_c", "vmmate"], false)
        .is_some_and(|dir| crate::guestfs::remove_if_unchanged(&dir, "gpu-dump", stamp))
}

/// A command's Debug line for the dumped frame's log, bounded while it is formatted.
pub(crate) fn command_line(cmd: &dyn std::fmt::Debug) -> String {
    plan::debug_bounded(cmd, 4000)
}

/// The blits of one image capture into `buf`.
fn encode_image(
    cb: &mut CommandBuffer,
    t: &Texture,
    im: &Image,
    plan: &Plan,
    buf: &Buffer,
    w: u32,
) -> Result<(), String> {
    let blit = cb.blit();
    let row = im.row as usize;
    let image = row * im.rows as usize;
    let copy = |blit: &mut vmmate_metal::BlitEncoder,
                slice: u32,
                b: vmmate_metal::TexBox,
                offset: usize,
                pitches: (usize, usize)| match im.aspect {
        Some(a) => blit.copy_aspect_to_buffer(t, a, (0, slice), b, buf, offset, pitches),
        None => blit.copy_box_to_buffer(t, 0, slice, b, buf, offset, pitches),
    };
    match plan.sample {
        Sample::Full if im.is_3d => copy(
            blit,
            0,
            ((0, 0, 0), (w, im.rows, im.images)),
            0,
            (row, image),
        ),
        Sample::Full => (0..im.images).try_for_each(|s| {
            copy(
                blit,
                s,
                ((0, 0, 0), (w, im.rows, 1)),
                s as usize * image,
                (row, image),
            )
        }),
        Sample::Rows { step, rows } => (0..rows).try_for_each(|i| {
            let r = i * step;
            let (img, y) = (
                (r / u64::from(im.rows)) as u32,
                (r % u64::from(im.rows)) as u32,
            );
            let (slice, z) = if im.is_3d { (0, img) } else { (img, 0) };
            copy(
                blit,
                slice,
                ((0, y, z), (w, 1, 1)),
                i as usize * row,
                (row, row),
            )
        }),
        Sample::Chunks { .. } => Err("chunked image".into()),
    }
}

/// The host's physical memory in bytes (0: unknown).
fn host_memory() -> u64 {
    // SAFETY: sysconf has no preconditions.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    if pages > 0 && size > 0 {
        (pages as u64).saturating_mul(size as u64)
    } else {
        0
    }
}
