//! A call-recording `Enc12` for CPU tests (plan §13.2 M9). Every call is checked against the
//! Metal 4 rules the real wrappers would hit (begin before encoders, residency after begin, one
//! encoder at a time, render calls only in a render encoder…) and panics on a violation.

use super::enc::{
    Attachment, Backend12, BufImage, Enc12, IndexType, LoadAction, PassDesc, Prim, Raster, Scissor,
    Stages, StoreAction, Sub, Viewport, VisMode, Visibility,
};
use super::reg::{Obj12, Reg12};

/// Mock Metal objects carry the executor id they stand for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct M(pub u32);

pub(crate) struct MockB;

impl Backend12 for MockB {
    type Buffer = M;
    type Texture = M;
    type RenderPso = M;
    type ComputePso = M;
    type DepthStencil = M;
    type CounterHeap = M;
}

/// An attachment as recorded: (texture id, level, slice).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Att {
    pub index: u32,
    pub tex: (u32, u32, u32),
    pub load: LoadAction,
    pub store: StoreAction,
    pub clear: [f64; 4],
    pub resolve: Option<(u32, u32, u32)>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Pass {
    pub colors: Vec<Att>,
    pub depth: Option<Att>,
    pub stencil: Option<Att>,
    pub width: u32,
    pub height: u32,
    pub samples: u32,
    /// (buffer id, accumulate).
    pub visibility: Option<(u32, bool)>,
    pub suspending: bool,
    pub resuming: bool,
}

impl Pass {
    /// The attachments' subresources, which a resumed pass must repeat.
    fn targets(&self) -> Vec<(u32, u32, u32)> {
        let mut t: Vec<_> = self.colors.iter().map(|a| a.tex).collect();
        t.extend(self.depth.iter().chain(&self.stencil).map(|a| a.tex));
        t
    }
}

fn sub(s: Sub<'_, MockB>) -> (u32, u32, u32) {
    (s.tex.0, s.level, s.slice)
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Call {
    BeginBuffer,
    UseResidency,
    EndBuffer,
    OpenRender(Pass),
    OpenCompute,
    EndEncoder,
    QueueBarrier(Stages, Stages, Visibility),
    EncoderBarrier(Stages, Stages, Visibility),
    SetAddress(u32, u64),
    SetVb(u32, u64, u32),
    Sampler(u32, u64),
    RenderPso(u32),
    DepthStencil(Option<u32>),
    Raster(Raster),
    Viewports(Vec<Viewport>),
    Scissors(Vec<Scissor>),
    Blend([f32; 4]),
    StencilRef(u32, u32),
    DepthBounds(f32, f32),
    Store(Attachment, StoreAction),
    Draw {
        prim: Prim,
        start: u32,
        count: u32,
        instances: u32,
        base_instance: u32,
    },
    DrawIndexed {
        prim: Prim,
        ty: IndexType,
        addr: u64,
        len: u64,
        count: u32,
        instances: u32,
        base_vertex: i32,
        base_instance: u32,
    },
    DrawIndirect(Prim, u64),
    DrawIndexedIndirect(Prim, IndexType, u64, u64, u64),
    DrawMesh([u32; 3], [u32; 3], [u32; 3]),
    DrawMeshIndirect(u64, [u32; 3], [u32; 3]),
    ComputePso(u32),
    Dispatch([u32; 3], [u32; 3]),
    DispatchIndirect(u64, [u32; 3]),
    CopyBuffer {
        src: u32,
        src_off: u64,
        dst: u32,
        dst_off: u64,
        len: u64,
    },
    CopyTexture {
        src: (u32, u32, u32),
        origin: [u32; 3],
        size: [u32; 3],
        dst: (u32, u32, u32),
        dst_origin: [u32; 3],
    },
    CopyBufToTex {
        src: u32,
        layout: BufImage,
        size: [u32; 3],
        dst: (u32, u32, u32),
        dst_origin: [u32; 3],
    },
    CopyTexToBuf {
        src: (u32, u32, u32),
        origin: [u32; 3],
        size: [u32; 3],
        dst: u32,
        layout: BufImage,
    },
    Fill {
        buf: u32,
        off: u64,
        len: u64,
        value: u8,
    },
    Timestamp(u32, u32),
    Visibility(VisMode, u64),
    /// A timestamp into the job's counter heap entry.
    Stamp(u32),
    ResolveStamps {
        first: u32,
        n: u32,
        dst: u32,
        offset: u64,
    },
    StampFence,
}

impl Call {
    /// A compact name for trace comparisons.
    pub(crate) fn short(&self) -> String {
        let load = |l: LoadAction| match l {
            LoadAction::DontCare => "dc",
            LoadAction::Load => "load",
            LoadAction::Clear => "clear",
        };
        match self {
            Call::BeginBuffer => "begin".into(),
            Call::UseResidency => "residency".into(),
            Call::EndBuffer => "endbuf".into(),
            Call::OpenRender(p) => {
                let mut parts: Vec<String> = p
                    .colors
                    .iter()
                    .map(|a| format!("c{}:t{} {}", a.index, a.tex.0, load(a.load)))
                    .collect();
                if let Some(d) = &p.depth {
                    parts.push(format!("d:t{} {}", d.tex.0, load(d.load)));
                }
                if let Some(s) = &p.stencil {
                    parts.push(format!("s:t{} {}", s.tex.0, load(s.load)));
                }
                if let Some((b, acc)) = p.visibility {
                    parts.push(format!("vis:b{b}{}", if acc { "" } else { "(reset)" }));
                }
                let chain = match (p.suspending, p.resuming) {
                    (false, false) => "",
                    (true, false) => "+susp",
                    (false, true) => "+res",
                    (true, true) => "+res+susp",
                };
                format!("render[{}]{chain}", parts.join(", "))
            }
            Call::OpenCompute => "compute".into(),
            Call::EndEncoder => "end".into(),
            Call::QueueBarrier(a, b, v) => {
                let all = *a == Stages::ALL && *b == Stages::ALL;
                let base = if all {
                    "qbar".to_string()
                } else {
                    format!("qbar({:x}->{:x})", a.0, b.0)
                };
                if *v == Visibility::ALIAS {
                    format!("{base}+alias")
                } else {
                    base
                }
            }
            Call::EncoderBarrier(a, b, v) => {
                let alias = if *v == Visibility::ALIAS {
                    "+alias"
                } else {
                    ""
                };
                format!("ebar({}->{}){alias}", stages(*a), stages(*b))
            }
            Call::SetAddress(0, _) => "root".into(),
            Call::SetAddress(1, _) => "heaps".into(),
            Call::SetAddress(i, _) => format!("addr{i}"),
            Call::SetVb(i, _, s) => format!("vb{i}/{s}"),
            Call::Sampler(i, _) => format!("sampler{i}"),
            Call::RenderPso(p) => format!("pso{p}"),
            Call::DepthStencil(_) => "ds".into(),
            Call::Raster(_) => "raster".into(),
            Call::Viewports(_) => "viewports".into(),
            Call::Scissors(_) => "scissors".into(),
            Call::Blend(_) => "blend".into(),
            Call::StencilRef(..) => "sref".into(),
            Call::DepthBounds(..) => "bounds".into(),
            Call::Store(a, s) => format!("store {a:?} {s:?}"),
            Call::Draw { .. } => "draw".into(),
            Call::DrawIndexed { .. } => "drawidx".into(),
            Call::DrawIndirect(..) => "drawind".into(),
            Call::DrawIndexedIndirect(..) => "drawidxind".into(),
            Call::DrawMesh(..) => "mesh".into(),
            Call::DrawMeshIndirect(..) => "meshind".into(),
            Call::ComputePso(p) => format!("cpso{p}"),
            Call::Dispatch(..) => "dispatch".into(),
            Call::DispatchIndirect(..) => "dispatchind".into(),
            Call::CopyBuffer { src, dst, .. } => format!("copy b{src}->b{dst}"),
            Call::CopyTexture { src, dst, .. } => format!("copy t{}->t{}", src.0, dst.0),
            Call::CopyBufToTex { src, dst, .. } => format!("copy b{src}->t{}", dst.0),
            Call::CopyTexToBuf { src, dst, .. } => format!("copy t{}->b{dst}", src.0),
            Call::Fill { buf, value, .. } => format!("fill b{buf}={value}"),
            Call::Timestamp(..) => "timestamp".into(),
            Call::Visibility(VisMode::Disabled, _) => "vis off".into(),
            Call::Visibility(m, off) => format!("vis {m:?}@{off}"),
            Call::Stamp(i) => format!("stamp{i}"),
            Call::ResolveStamps {
                first,
                n,
                dst,
                offset,
            } => format!("resolve stamps {first}+{n}->b{dst}@{offset}"),
            Call::StampFence => "fence stamps".into(),
        }
    }
}

fn stages(s: Stages) -> String {
    let names = [
        (Stages::VERTEX, "V"),
        (Stages::FRAGMENT, "F"),
        (Stages::OBJECT, "O"),
        (Stages::MESH, "M"),
        (Stages::DISPATCH, "D"),
        (Stages::BLIT, "B"),
    ];
    names
        .iter()
        .filter(|(st, _)| s.intersects(*st))
        .map(|(_, n)| *n)
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Render,
    Compute,
}

/// What the device residency set holds (mtl4.rs `Residency12`): every Reg12 buffer (the
/// executor adds each one, query heaps included, before it inserts it) and the data pages.
#[derive(Clone, Debug, Default)]
pub(crate) struct Resident {
    pub ids: Vec<u32>,
    /// (GPU address, length).
    pub ranges: Vec<(u64, u64)>,
}

#[derive(Default)]
pub(crate) struct MockEnc12 {
    pub calls: Vec<Call>,
    /// When set, every buffer and GPU address a call names must be resident.
    pub resident: Option<Resident>,
    in_buffer: bool,
    open: Option<Kind>,
    /// Refuse the next render encoder (Metal returned nil).
    pub refuse_render: bool,
    /// Attachments of the open pass whose store action is still Unknown, and the pass size.
    unknown: Vec<Attachment>,
    pass_size: (u32, u32),
    /// The open pass has a visibility result buffer.
    pass_vis: bool,
    /// The open pass suspends: its descriptor.
    suspending: Option<Pass>,
    /// A suspended pass waiting for its resume: its descriptor, which the resume must repeat.
    /// Metal allows no other encoder or command-buffer operation in between, and one
    /// command-buffer boundary at most (the next list's begin; an aborted list's end commits
    /// nothing).
    pub suspended: Option<Pass>,
    suspended_begins: u32,
    /// The open encoder has had its H1 queue barrier (after and before every stage).
    ordered: bool,
    /// Timestamps the last stamp fence covers.
    fenced: u32,
    /// The command buffer being recorded has had its counter heap resolve.
    resolved: bool,
    /// Entries of the job's counter heap (0: the job has none).
    pub stamp_cap: u32,
    /// [`Enc12::stamp_scale`].
    pub stamp_scale: Option<(u32, u32)>,
    pub stamps: u32,
}

impl MockEnc12 {
    /// A mock whose residency set is `reg`'s buffers (and its dummy) and the data pages from
    /// `pages` on.
    pub(crate) fn on(reg: &Reg12<MockB>, pages: u64) -> Self {
        let mut r = Resident::default();
        for o in reg.buffers() {
            if let Obj12::Buffer(b) = &*o {
                r.ids.push(b.buf.0);
                r.ranges.push((b.addr, b.len));
            }
        }
        r.ranges.push((pages, 1 << 32));
        MockEnc12 {
            resident: Some(r),
            ..MockEnc12::default()
        }
    }

    fn resident_buf(&self, b: &M, what: &str) {
        if let Some(r) = &self.resident {
            assert!(
                r.ids.contains(&b.0),
                "{what}: buffer {} is not resident",
                b.0
            );
        }
    }

    fn resident_addr(&self, a: u64, what: &str) {
        if let Some(r) = &self.resident {
            assert!(
                r.ranges.iter().any(|&(s, l)| a >= s && a - s < l),
                "{what}: address {a:#x} is in no resident buffer"
            );
        }
    }

    pub(crate) fn trace(&self) -> Vec<String> {
        self.calls.iter().map(Call::short).collect()
    }

    fn rec(&mut self, c: Call) {
        self.calls.push(c);
    }

    fn need(&self, k: Kind, what: &str) {
        assert!(self.in_buffer, "{what} outside a command buffer");
        assert_eq!(self.open, Some(k), "{what} needs a {k:?} encoder");
    }

    fn need_any(&self, what: &str) {
        assert!(
            self.in_buffer && self.open.is_some(),
            "{what} needs an open encoder"
        );
    }

    fn not_suspended(&self, what: &str) {
        assert!(
            self.suspended.is_none(),
            "{what} between a suspended pass and its resume"
        );
    }
}

impl Enc12 for MockEnc12 {
    type B = MockB;

    fn begin_buffer(&mut self) {
        assert!(!self.in_buffer, "begin inside a command buffer");
        self.resolved = false;
        if self.suspended.is_some() {
            self.suspended_begins += 1;
            assert_eq!(
                self.suspended_begins, 1,
                "a command buffer split between a suspended pass and its resume"
            );
        }
        self.in_buffer = true;
        self.rec(Call::BeginBuffer);
    }
    fn use_residency(&mut self) {
        assert!(
            self.in_buffer && self.open.is_none(),
            "residency must follow begin (forum 840795)"
        );
        self.rec(Call::UseResidency);
    }
    fn end_buffer(&mut self) {
        assert!(
            self.in_buffer && self.open.is_none(),
            "end of a command buffer with an encoder open"
        );
        self.in_buffer = false;
        self.rec(Call::EndBuffer);
    }
    fn open_render(&mut self, desc: &PassDesc<'_, MockB>) -> bool {
        assert!(
            self.in_buffer && self.open.is_none(),
            "render pass inside another encoder"
        );
        if std::mem::take(&mut self.refuse_render) {
            return false;
        }
        if let Some((b, _)) = desc.visibility {
            self.resident_buf(b, "visibility buffer");
        }
        let att = |index: u32, s: Sub<'_, MockB>, load, store, clear| Att {
            index,
            tex: sub(s),
            load,
            store,
            clear,
            resolve: None,
        };
        let pass = Pass {
            colors: desc
                .colors
                .iter()
                .map(|c| Att {
                    resolve: c.resolve.map(sub),
                    ..att(c.index, c.target, c.load, c.store, c.clear)
                })
                .collect(),
            depth: desc
                .depth
                .as_ref()
                .map(|d| att(0, d.target, d.load, d.store, [d.clear, 0.0, 0.0, 0.0])),
            stencil: desc.stencil.as_ref().map(|d| {
                att(
                    0,
                    d.target,
                    d.load,
                    d.store,
                    [f64::from(d.clear), 0.0, 0.0, 0.0],
                )
            }),
            width: desc.width,
            height: desc.height,
            samples: desc.samples,
            visibility: desc.visibility.map(|(b, acc)| (b.0, acc)),
            suspending: desc.suspending,
            resuming: desc.resuming,
        };
        assert!(pass.colors.len() <= 8, "Metal has 8 colour attachments");
        if pass.resuming {
            let s = self.suspended.take();
            assert_eq!(
                s.as_ref().map(Pass::targets),
                Some(pass.targets()),
                "a resume needs the suspended pass's attachments"
            );
            let plain = |p: &Pass| Pass {
                suspending: false,
                resuming: false,
                ..p.clone()
            };
            assert_eq!(
                s.as_ref().map(plain),
                Some(plain(&pass)),
                "Metal commit validation: the resuming pass descriptor equals the suspended one"
            );
        } else {
            self.not_suspended("render pass");
        }
        self.suspending = pass.suspending.then(|| pass.clone());
        self.pass_vis = pass.visibility.is_some();
        self.unknown.clear();
        for c in &pass.colors {
            if c.store == StoreAction::Unknown {
                self.unknown.push(Attachment::Color(c.index));
            }
        }
        if pass
            .depth
            .as_ref()
            .is_some_and(|d| d.store == StoreAction::Unknown)
        {
            self.unknown.push(Attachment::Depth);
        }
        if pass
            .stencil
            .as_ref()
            .is_some_and(|d| d.store == StoreAction::Unknown)
        {
            self.unknown.push(Attachment::Stencil);
        }
        self.pass_size = (pass.width, pass.height);
        self.open = Some(Kind::Render);
        self.ordered = false;
        self.rec(Call::OpenRender(pass));
        true
    }
    fn open_compute(&mut self) -> bool {
        assert!(
            self.in_buffer && self.open.is_none(),
            "compute encoder inside another encoder"
        );
        self.not_suspended("compute encoder");
        self.open = Some(Kind::Compute);
        self.ordered = false;
        self.rec(Call::OpenCompute);
        true
    }
    fn end_encoder(&mut self) {
        self.need_any("endEncoding");
        assert!(
            self.unknown.is_empty(),
            "endEncoding with store actions still Unknown: {:?}",
            self.unknown
        );
        if self.open == Some(Kind::Render) {
            self.suspended = self.suspending.take();
            self.suspended_begins = 0;
        }
        self.open = None;
        self.rec(Call::EndEncoder);
    }
    fn queue_barrier(&mut self, after: Stages, before: Stages, vis: Visibility) {
        self.need_any("queue barrier");
        self.ordered |= after == Stages::ALL && before == Stages::ALL;
        self.rec(Call::QueueBarrier(after, before, vis));
    }
    fn encoder_barrier(&mut self, after: Stages, before: Stages, vis: Visibility) {
        self.need_any("encoder barrier");
        if self.open == Some(Kind::Render) {
            assert!(
                !(after.intersects(Stages::FRAGMENT) && before.intersects(Stages::PRE_RASTER)),
                "fragment → pre-raster barrier inside a pass (M4)"
            );
        }
        self.rec(Call::EncoderBarrier(after, before, vis));
    }
    fn set_address(&mut self, index: u32, addr: u64) {
        self.need_any("setAddress");
        self.resident_addr(addr, "setAddress");
        self.rec(Call::SetAddress(index, addr));
    }
    fn set_vertex_buffer(&mut self, index: u32, addr: u64, stride: u32) {
        self.need(Kind::Render, "vertex buffer");
        self.resident_addr(addr, "vertex buffer");
        self.rec(Call::SetVb(index, addr, stride));
    }
    fn set_sampler(&mut self, index: u32, id: u64) {
        self.need_any("setSamplerID");
        self.rec(Call::Sampler(index, id));
    }
    fn set_render_pso(&mut self, pso: &M) {
        self.need(Kind::Render, "render PSO");
        self.rec(Call::RenderPso(pso.0));
    }
    fn set_depth_stencil(&mut self, ds: Option<&M>) {
        self.need(Kind::Render, "depth-stencil state");
        self.rec(Call::DepthStencil(ds.map(|d| d.0)));
    }
    fn set_raster(&mut self, r: &Raster) {
        self.need(Kind::Render, "raster state");
        self.rec(Call::Raster(*r));
    }
    fn set_viewports(&mut self, v: &[Viewport]) {
        self.need(Kind::Render, "viewports");
        self.rec(Call::Viewports(v.to_vec()));
    }
    fn set_scissors(&mut self, s: &[Scissor]) {
        self.need(Kind::Render, "scissors");
        let (w, h) = self.pass_size;
        assert!(
            s.iter()
                .all(|r| u64::from(r.x) + u64::from(r.w) <= u64::from(w)
                    && u64::from(r.y) + u64::from(r.h) <= u64::from(h)),
            "scissor outside the {w}x{h} pass: {s:?}"
        );
        self.rec(Call::Scissors(s.to_vec()));
    }
    fn set_blend_color(&mut self, rgba: [f32; 4]) {
        self.need(Kind::Render, "blend color");
        self.rec(Call::Blend(rgba));
    }
    fn set_stencil_ref(&mut self, front: u32, back: u32) {
        self.need(Kind::Render, "stencil ref");
        self.rec(Call::StencilRef(front, back));
    }
    fn set_depth_bounds(&mut self, min: f32, max: f32) {
        self.need(Kind::Render, "depth bounds");
        self.rec(Call::DepthBounds(min, max));
    }
    fn set_store(&mut self, att: Attachment, action: StoreAction) {
        self.need(Kind::Render, "store action");
        self.unknown.retain(|a| *a != att);
        self.rec(Call::Store(att, action));
    }
    fn draw(&mut self, prim: Prim, start: u32, count: u32, instances: u32, base_instance: u32) {
        self.need(Kind::Render, "draw");
        self.rec(Call::Draw {
            prim,
            start,
            count,
            instances,
            base_instance,
        });
    }
    fn draw_indexed(
        &mut self,
        prim: Prim,
        ty: IndexType,
        addr: u64,
        len: u64,
        count: u32,
        instances: u32,
        base_vertex: i32,
        base_instance: u32,
    ) {
        self.need(Kind::Render, "indexed draw");
        self.resident_addr(addr, "index buffer");
        self.rec(Call::DrawIndexed {
            prim,
            ty,
            addr,
            len,
            count,
            instances,
            base_vertex,
            base_instance,
        });
    }
    fn draw_indirect(&mut self, prim: Prim, args: u64) {
        self.need(Kind::Render, "indirect draw");
        self.resident_addr(args, "indirect arguments");
        self.rec(Call::DrawIndirect(prim, args));
    }
    fn draw_indexed_indirect(
        &mut self,
        prim: Prim,
        ty: IndexType,
        index_addr: u64,
        index_len: u64,
        args: u64,
    ) {
        self.need(Kind::Render, "indexed indirect draw");
        self.resident_addr(index_addr, "index buffer");
        self.resident_addr(args, "indirect arguments");
        self.rec(Call::DrawIndexedIndirect(
            prim, ty, index_addr, index_len, args,
        ));
    }
    fn draw_mesh(&mut self, groups: [u32; 3], object_threads: [u32; 3], mesh_threads: [u32; 3]) {
        self.need(Kind::Render, "mesh draw");
        self.rec(Call::DrawMesh(groups, object_threads, mesh_threads));
    }
    fn draw_mesh_indirect(&mut self, args: u64, object_threads: [u32; 3], mesh_threads: [u32; 3]) {
        self.need(Kind::Render, "indirect mesh draw");
        self.resident_addr(args, "indirect arguments");
        self.rec(Call::DrawMeshIndirect(args, object_threads, mesh_threads));
    }
    fn set_compute_pso(&mut self, pso: &M) {
        self.need(Kind::Compute, "compute PSO");
        self.rec(Call::ComputePso(pso.0));
    }
    fn dispatch(&mut self, groups: [u32; 3], threads: [u32; 3]) {
        self.need(Kind::Compute, "dispatch");
        self.rec(Call::Dispatch(groups, threads));
    }
    fn dispatch_indirect(&mut self, args: u64, threads: [u32; 3]) {
        self.need(Kind::Compute, "indirect dispatch");
        self.resident_addr(args, "indirect arguments");
        self.rec(Call::DispatchIndirect(args, threads));
    }
    fn copy_buffer(&mut self, src: &M, src_off: u64, dst: &M, dst_off: u64, len: u64) {
        self.need(Kind::Compute, "buffer copy");
        self.resident_buf(src, "copy source");
        self.resident_buf(dst, "copy destination");
        self.rec(Call::CopyBuffer {
            src: src.0,
            src_off,
            dst: dst.0,
            dst_off,
            len,
        });
    }
    fn copy_texture(
        &mut self,
        src: Sub<'_, MockB>,
        origin: [u32; 3],
        size: [u32; 3],
        dst: Sub<'_, MockB>,
        dst_origin: [u32; 3],
    ) {
        self.need(Kind::Compute, "texture copy");
        self.rec(Call::CopyTexture {
            src: sub(src),
            origin,
            size,
            dst: sub(dst),
            dst_origin,
        });
    }
    fn copy_buffer_to_texture(
        &mut self,
        src: &M,
        layout: BufImage,
        size: [u32; 3],
        dst: Sub<'_, MockB>,
        dst_origin: [u32; 3],
    ) {
        self.need(Kind::Compute, "buffer to texture copy");
        self.resident_buf(src, "copy source");
        self.rec(Call::CopyBufToTex {
            src: src.0,
            layout,
            size,
            dst: sub(dst),
            dst_origin,
        });
    }
    fn copy_texture_to_buffer(
        &mut self,
        src: Sub<'_, MockB>,
        origin: [u32; 3],
        size: [u32; 3],
        dst: &M,
        layout: BufImage,
    ) {
        self.need(Kind::Compute, "texture to buffer copy");
        self.resident_buf(dst, "copy destination");
        self.rec(Call::CopyTexToBuf {
            src: sub(src),
            origin,
            size,
            dst: dst.0,
            layout,
        });
    }
    fn fill_buffer(&mut self, buf: &M, off: u64, len: u64, value: u8) {
        self.need(Kind::Compute, "fill");
        self.resident_buf(buf, "fill");
        self.rec(Call::Fill {
            buf: buf.0,
            off,
            len,
            value,
        });
    }
    fn write_timestamp(&mut self, heap: &M, index: u32) {
        self.need_any("timestamp");
        self.rec(Call::Timestamp(heap.0, index));
    }
    fn set_visibility_mode(&mut self, mode: VisMode, offset: u64) {
        self.need(Kind::Render, "visibility result mode");
        if mode != VisMode::Disabled {
            assert!(self.pass_vis, "counting without a visibility buffer");
            assert!(offset.is_multiple_of(8), "visibility offset {offset}");
            assert!(
                offset <= 65528,
                "visibility offset {offset} past ANGLE's Apple-silicon cap"
            );
        }
        self.rec(Call::Visibility(mode, offset));
    }
    fn timestamp(&mut self) -> Option<u32> {
        assert!(self.in_buffer, "timestamp outside a command buffer");
        assert_ne!(
            self.open,
            Some(Kind::Compute),
            "a compute-encoder timestamp (never resolved on the GPU, probe 2026-11-26)"
        );
        assert_eq!(
            self.open,
            Some(Kind::Render),
            "a command-buffer timestamp (writeTimestampIntoHeap: holds no later work back; 23 of \
             500 were written after the next pass's stamp, probe 2026-11-27)"
        );
        assert!(
            self.ordered,
            "a timestamp in a render encoder without its H1 queue barrier (not after all earlier \
             work)"
        );
        if self.stamps >= self.stamp_cap {
            return None;
        }
        self.stamps += 1;
        self.rec(Call::Stamp(self.stamps - 1));
        Some(self.stamps - 1)
    }
    fn stamp_scale(&self) -> Option<(u32, u32)> {
        self.stamp_scale
    }
    fn stamp_fence(&mut self) {
        self.need(Kind::Compute, "timestamp fence");
        self.fenced = self.stamps;
        self.rec(Call::StampFence);
    }
    fn resolve_timestamps(&mut self, first: u32, n: u32, dst: &M, offset: u64) {
        assert!(
            self.in_buffer && self.open.is_none(),
            "resolveCounterHeap with an encoder open"
        );
        self.not_suspended("counter heap resolve");
        assert!(
            n > 0 && first + n <= self.stamps && offset.is_multiple_of(8),
            "resolve of unwritten entries {first}+{n} at {offset}"
        );
        assert!(
            first + n <= self.fenced,
            "resolve of entries {first}+{n} no stamp fence covers"
        );
        assert!(
            !std::mem::replace(&mut self.resolved, true),
            "a second resolveCounterHeap in one command buffer (Metal drops it, mtl4probe k)"
        );
        self.resident_buf(dst, "counter heap resolve destination");
        self.rec(Call::ResolveStamps {
            first,
            n,
            dst: dst.0,
            offset,
        });
    }
}
