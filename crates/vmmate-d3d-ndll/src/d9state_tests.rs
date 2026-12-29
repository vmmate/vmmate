//! D9N §6f S2 group 1: the setters and getters on the mock guest, against a core driven directly
//! (the oracle), with com.rs's HRESULTs and holds.
use std::sync::Arc;

use vmmate_d3d_w64abi::methods::METHODS;
use vmmate_d3d9::format::d3dfmt;

use super::*;
use crate::d3d9::core::{
    Core, Graveyard, ImageDesc, ImageKind, create_buffer, create_image, pool, usage,
};
use crate::d9dev::tests::{BLOCK, World9, params};
use crate::d9dev::{Surf9, Tex9, new_object};

/// Scratch guest memory below the d9 block.
pub(crate) const BUF: u32 = 0x13_9000;
const OUT: u32 = 0x13_f000;
const OUT2: u32 = 0x13_f010;
const OUT3: u32 = 0x13_f020;

fn id(name: &str) -> u16 {
    METHODS
        .iter()
        .position(|m| m.iface == "IDirect3DDevice9" && m.name == name)
        .unwrap() as u16
}

pub(crate) struct T {
    pub(crate) w: World9,
    pub(crate) dev: Handle,
    pub(crate) face: u32,
}

impl T {
    pub(crate) fn new() -> T {
        let w = World9::new();
        crate::d9arena::HOST_ARM.set(true);
        let c = w.device(false);
        T {
            w,
            dev: c.device,
            face: c.face,
        }
    }

    pub(crate) fn call(&self, name: &str, args: &[u32]) -> u32 {
        let mut words = vec![self.face];
        words.extend(args);
        self.w.call(id(name), &words)
    }

    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut Guard<'_>) -> R) -> R {
        let mut guard = self.w.t.lock(self.w.t.peek(self.dev).unwrap().domain);
        f(&mut guard)
    }

    pub(crate) fn image(&self, kind: ImageKind, usage_: u32) -> Arc<c::Image> {
        self.with(|guard| {
            let (d, _) = parts(guard).unwrap();
            let desc = ImageDesc {
                kind,
                d3dfmt: if usage_ & usage::DEPTHSTENCIL != 0 {
                    d3dfmt::D24S8
                } else {
                    d3dfmt::A8R8G8B8
                },
                width: 64,
                height: 32,
                depth: 1,
                levels: 1,
                usage: usage_,
                pool: pool::DEFAULT,
                samples: 1,
                lockable: true,
            };
            Arc::new(create_image(d.recorder.as_mut(), &d.core.graveyard, desc).unwrap())
        })
    }

    pub(crate) fn object(&self, kind: Kind, obj: Obj9) -> (Handle, u32) {
        self.with(|guard| {
            let dom = guard.handle();
            let (d, mut objs) = parts(guard).unwrap();
            let slab = d.slab.clone();
            new_object(&self.w.g, &slab, &mut objs, dom, kind, obj).unwrap()
        })
    }

    pub(crate) fn texture(&self) -> (Handle, u32) {
        let img = self.image(ImageKind::Texture, 0);
        self.object(Kind::Texture9, Obj9::Texture(Box::new(Tex9::new(img))))
    }

    pub(crate) fn surface(&self, usage_: u32, implicit: bool) -> (Handle, u32) {
        let kind = if usage_ & usage::DEPTHSTENCIL != 0 {
            ImageKind::DepthStencil
        } else {
            ImageKind::RenderTarget
        };
        let img = self.image(kind, usage_);
        self.object(
            Kind::Surface9,
            Obj9::Surface(Box::new(Surf9::new(img, 0, implicit))),
        )
    }

    pub(crate) fn vertex_buffer(&self) -> (Handle, u32) {
        let b = self.with(|guard| {
            let (d, _) = parts(guard).unwrap();
            create_buffer(
                d.recorder.as_mut(),
                &d.core.graveyard,
                256,
                usage::DYNAMIC | usage::WRITEONLY,
                pool::DEFAULT,
                0,
                0,
            )
            .unwrap()
        });
        self.object(Kind::VertexBuffer9, Obj9::Buffer(Arc::new(b)))
    }

    pub(crate) fn holds(&self, h: Handle) -> Option<u32> {
        self.with(|guard| guard.objs().body(h).map(|(_, b)| b.holds))
    }

    pub(crate) fn live(&self, h: Handle) -> bool {
        self.with(|guard| guard.objs().kind(h).is_some())
    }

    pub(crate) fn words(&self, at: u32, n: usize) -> Vec<u32> {
        (0..n as u32)
            .map(|i| self.w.g.peek_u32(at + 4 * i))
            .collect()
    }

    pub(crate) fn poke(&self, at: u32, w: &[u32]) {
        self.w.g.poke(at, &bytes_of(w));
    }
}

pub(crate) fn oracle() -> Core {
    let p = crate::d9dev::present_params(&params());
    Core::new(
        Arc::new(Graveyard::default()),
        p.width,
        p.height,
        p.auto_depth_stencil,
    )
}

fn f(v: f32) -> u32 {
    v.to_bits()
}

#[test]
fn setters_match_the_core_and_getters_read_them_back() {
    let t = T::new();
    let mut o = oracle();
    assert_eq!(t.call("SetRenderState", &[7, 0]), 0);
    o.set_render_state(7, 0);
    assert_eq!(t.call("SetTextureStageState", &[1, 1, 2]), 0);
    o.set_stage_state(1, 1, 2);
    assert_eq!(t.call("SetSamplerState", &[257, 5, 3]), 0);
    o.set_sampler_state(257, 5, 3);
    let m: Vec<u32> = (0..16).map(|i| f(i as f32 * 0.5)).collect();
    t.poke(BUF, &m);
    assert_eq!(t.call("SetTransform", &[256, BUF]), 0);
    o.set_transform(
        256,
        std::array::from_fn(|i| std::array::from_fn(|j| (i * 4 + j) as f32 * 0.5)),
    );
    let vp = [1, 2, 300, 200, f(0.25), f(0.75)];
    t.poke(BUF, &vp);
    assert_eq!(t.call("SetViewport", &[BUF]), 0);
    let mat: Vec<u32> = (0..17).map(|i| f(i as f32)).collect();
    t.poke(BUF + 0x100, &mat);
    assert_eq!(t.call("SetMaterial", &[BUF + 0x100]), 0);
    let mut light: Vec<u32> = (0..26).map(|i| f(i as f32 + 0.5)).collect();
    light[0] = 3;
    t.poke(BUF + 0x200, &light);
    assert_eq!(t.call("SetLight", &[2, BUF + 0x200]), 0);
    assert_eq!(t.call("LightEnable", &[2, 1]), 0);
    t.poke(BUF + 0x300, &[f(1.0), f(2.0), f(3.0), f(4.0)]);
    assert_eq!(t.call("SetClipPlane", &[1, BUF + 0x300]), 0);
    t.poke(BUF + 0x310, &[4, 5, 60, 70]);
    assert_eq!(t.call("SetScissorRect", &[BUF + 0x310]), 0);
    let consts: Vec<u32> = (0..12).map(|i| f(i as f32)).collect();
    t.poke(BUF + 0x400, &consts);
    assert_eq!(t.call("SetVertexShaderConstantF", &[10, BUF + 0x400, 3]), 0);
    let fv: Vec<[f32; 4]> = (0..3)
        .map(|i| std::array::from_fn(|j| (i * 4 + j) as f32))
        .collect();
    o.set_vs_f(10, &fv).unwrap();
    t.poke(BUF + 0x500, &[1, 2, 3, 0xffff_fffe]);
    assert_eq!(t.call("SetPixelShaderConstantI", &[4, BUF + 0x500, 1]), 0);
    o.set_ps_i(4, &[[1, 2, 3, -2]]).unwrap();
    t.poke(BUF + 0x600, &[0, 7, 1]);
    assert_eq!(t.call("SetVertexShaderConstantB", &[2, BUF + 0x600, 3]), 0);
    o.set_vs_b(2, &[0, 1, 1]).unwrap();
    assert_eq!(
        t.call("SetStreamSourceFreq", &[1, c::stream_freq::INDEXEDDATA | 2]),
        0
    );
    assert_eq!(t.call("SetCurrentTexturePalette", &[9]), 0);
    t.with(|guard| {
        let d = parts(guard).unwrap().0;
        assert_eq!(d.core.rs.get(7), o.rs.get(7));
        assert_eq!(d.core.tss[1].get(1), o.tss[1].get(1));
        assert_eq!(d.core.ss[c::sampler_slot(257).unwrap()].get(5), Some(&3));
        assert_eq!(d.core.transform(256), o.transform(256));
        assert_eq!(d.core.viewport.width, 300);
        assert_eq!(d.core.viewport.min_z, 0.25);
        assert_eq!(d.core.material.power, 16.0);
        assert_eq!(d.core.lights[2].unwrap().ty, 3);
        assert!(d.core.light_enabled[2]);
        assert_eq!(d.core.clip_planes[1], [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(d.core.scissor, [4, 5, 60, 70]);
        assert_eq!(d.core.vs_f, o.vs_f);
        assert_eq!(d.core.ps_i, o.ps_i);
        assert_eq!(d.core.vs_b, o.vs_b);
        assert_eq!(d.core.stream_freq[1], c::stream_freq::INDEXEDDATA | 2);
        assert_eq!(d.core.palette, 9);
    });
    assert_eq!(t.call("GetRenderState", &[7, OUT]), 0);
    assert_eq!(t.w.g.peek_u32(OUT), *o.rs.get(7).unwrap());
    assert_eq!(t.call("GetTransform", &[256, OUT]), 0);
    assert_eq!(t.words(OUT, 16), m);
    assert_eq!(t.call("GetViewport", &[OUT]), 0);
    assert_eq!(t.words(OUT, 6), vp);
    assert_eq!(t.call("GetMaterial", &[OUT]), 0);
    assert_eq!(t.words(OUT, 17), mat);
    assert_eq!(t.call("GetLight", &[2, OUT]), 0);
    assert_eq!(t.words(OUT, 26), light);
    assert_eq!(t.call("GetLightEnable", &[2, OUT]), 0);
    assert_eq!(t.w.g.peek_u32(OUT), 128, "an enabled light reads 128");
    assert_eq!(t.call("GetClipPlane", &[1, OUT]), 0);
    assert_eq!(t.words(OUT, 4), [f(1.0), f(2.0), f(3.0), f(4.0)]);
    assert_eq!(t.call("GetScissorRect", &[OUT]), 0);
    assert_eq!(t.words(OUT, 4), [4, 5, 60, 70]);
    assert_eq!(t.call("GetVertexShaderConstantF", &[10, OUT, 3]), 0);
    assert_eq!(t.words(OUT, 12), consts);
    assert_eq!(t.call("GetPixelShaderConstantI", &[4, OUT, 1]), 0);
    assert_eq!(t.words(OUT, 4), [1, 2, 3, 0xffff_fffe]);
    assert_eq!(t.call("GetVertexShaderConstantB", &[2, OUT, 3]), 0);
    assert_eq!(t.words(OUT, 3), [0, 1, 1]);
    assert_eq!(t.call("GetTextureStageState", &[1, 1, OUT]), 0);
    assert_eq!(t.w.g.peek_u32(OUT), 2);
    assert_eq!(t.call("GetSamplerState", &[257, 5, OUT]), 0);
    assert_eq!(t.w.g.peek_u32(OUT), 3);
    assert_eq!(t.call("GetStreamSourceFreq", &[1, OUT]), 0);
    assert_eq!(t.call("GetCurrentTexturePalette", &[OUT]), 0);
    assert_eq!(t.w.g.peek_u32(OUT), 9);
    let pal: Vec<u32> = (0..256).map(|i| i * 0x0101_0101).collect();
    t.poke(BUF + 0x800, &pal);
    assert_eq!(t.call("SetPaletteEntries", &[3, BUF + 0x800]), 0);
    assert_eq!(t.call("GetPaletteEntries", &[3, OUT - 0x1000]), 0);
    assert_eq!(t.words(OUT - 0x1000, 256), pal);
}

#[test]
fn refusals_answer_what_com_rs_answers() {
    let t = T::new();
    let ic = D3DERR_INVALIDCALL;
    assert_eq!(t.call("GetRenderState", &[7, 0]), ic);
    assert_eq!(t.call("GetRenderState", &[100_000, OUT]), ic);
    assert_eq!(t.call("SetTransform", &[256, 0]), ic);
    assert_eq!(t.call("SetViewport", &[0]), ic);
    assert_eq!(t.call("SetLight", &[0, 0]), ic);
    assert_eq!(t.call("GetLight", &[5, OUT]), ic, "an undefined light");
    assert_eq!(t.call("GetLightEnable", &[5, OUT]), ic);
    assert_eq!(t.call("SetVertexShaderConstantF", &[0, 0, 1]), ic);
    assert_eq!(
        t.call("GetVertexShaderConstantF", &[250, OUT, 10]),
        ic,
        "past the file"
    );
    assert_eq!(t.call("GetVertexShaderConstantF", &[0, 0, 1]), ic);
    assert_eq!(
        t.call(
            "SetStreamSourceFreq",
            &[0, c::stream_freq::INSTANCEDATA | 1]
        ),
        ic
    );
    assert_eq!(t.call("SetStreamSourceFreq", &[1, 0]), ic);
    assert_eq!(t.call("SetStreamSource", &[16, 0, 0, 0]), ic);
    assert_eq!(t.call("GetStreamSource", &[16, OUT, OUT2, OUT3]), ic);
    assert_eq!(t.call("GetPaletteEntries", &[77, OUT]), ic);
    assert_eq!(t.call("SetRenderTarget", &[0, 0]), ic);
    assert_eq!(t.call("SetRenderTarget", &[4, 0]), ic);
    assert_eq!(t.call("GetRenderTarget", &[0, 0]), ic);
    assert_eq!(t.call("GetRenderTarget", &[1, OUT]), D3DERR_NOTFOUND);
    assert_eq!(t.call("GetTexture", &[0, 0]), ic);
    assert_eq!(t.call("GetTexture", &[300, OUT]), ic);
    t.poke(OUT, &[0xdead]);
    assert_eq!(t.call("GetTexture", &[0, OUT]), 0);
    assert_eq!(
        t.w.g.peek_u32(OUT),
        0,
        "null_first: an unbound stage reads NULL"
    );
    t.poke(OUT, &[0xdead]);
    assert_eq!(t.call("GetVertexDeclaration", &[OUT]), 0);
    assert_eq!(
        t.w.g.peek_u32(OUT),
        0,
        "FV-3a: no declaration on a new device"
    );
    assert_eq!(t.call("BeginScene", &[]), 0);
    assert_eq!(t.call("BeginScene", &[]), ic);
    assert_eq!(t.call("EndScene", &[]), 0);
    assert_eq!(t.call("EndScene", &[]), ic);
    assert_eq!(t.call("ValidateDevice", &[OUT]), 0);
    assert_eq!(t.w.g.peek_u32(OUT), 1);
    assert_eq!(t.call("GetSoftwareVertexProcessing", &[]), 0);
    assert_eq!(t.call("GetNPatchMode", &[]), 0);
    t.poke(OUT2, &[9, 9]);
    assert_eq!(
        t.call("GetStreamSource", &[3, 0, OUT2, OUT3]),
        hr::E_POINTER,
        "windows-rs OutRef"
    );
    assert_eq!(t.w.g.peek_u32(OUT2), 0, "the offset is written first");
}

#[test]
fn constant_counts_are_bounded_before_they_are_read() {
    let t = T::new();
    let mut o = oracle();
    // 4096 vectors end exactly at the arena's end: an unbounded 5000 would fault
    let at = 0x18_0000 - 4096 * 16;
    let want = super::code(o.set_vs_f(0, &vec![[0.0; 4]; 4096]));
    assert_eq!(t.call("SetVertexShaderConstantF", &[0, at, 5000]), want);
    let at = 0x18_0000 - 4096 * 4;
    let want = super::code(o.set_vs_b(0, &vec![0; 4096]));
    assert_eq!(t.call("SetVertexShaderConstantB", &[0, at, u32::MAX]), want);
}

#[test]
fn a_bound_texture_is_held_inside_and_outlives_the_apps_release() {
    let t = T::new();
    let (tex, face) = t.texture();
    assert_eq!(t.w.count(t.face), 2, "the texture's count on its device");
    assert_eq!(t.call("SetTexture", &[0, face]), 0);
    assert_eq!(
        t.w.count(face),
        1,
        "an internal hold leaves the app's count"
    );
    assert_eq!(t.holds(tex), Some(1));
    assert_eq!(t.w.app_release(face), 0);
    assert!(t.live(tex), "the binding keeps it");
    assert_eq!(t.w.count(t.face), 1, "its count on the device went back");
    assert_eq!(t.call("GetTexture", &[0, OUT]), 0);
    assert_eq!(t.w.g.peek_u32(OUT), face);
    assert_eq!(t.w.count(face), 1);
    assert_eq!(
        t.w.count(t.face),
        2,
        "handed out again: its count on the device again"
    );
    assert_eq!(t.w.app_release(face), 0);
    assert_eq!(
        t.call("SetTexture", &[0, face]),
        0,
        "rebinding the same object"
    );
    assert_eq!(t.holds(tex), Some(1));
    assert_eq!(t.call("SetTexture", &[0, 0]), 0);
    assert!(!t.live(tex), "unbound with no count: destroyed");
    t.with(|guard| assert!(parts(guard).unwrap().0.core.textures[0].is_none()));
}

#[test]
fn a_bound_app_surface_takes_a_public_count_and_an_implicit_one_a_hold() {
    let t = T::new();
    let (s, face) = t.surface(usage::RENDERTARGET, false);
    assert_eq!(t.call("SetRenderTarget", &[1, face]), 0);
    assert_eq!(t.w.count(face), 2, "com.rs SurfHeld::App");
    assert_eq!(t.call("GetRenderTarget", &[1, OUT]), 0);
    assert_eq!(t.w.g.peek_u32(OUT), face);
    assert_eq!(t.w.count(face), 3);
    assert_eq!(t.call("SetRenderTarget", &[1, 0]), 0);
    assert_eq!(t.w.count(face), 2);
    assert_eq!(t.call("SetRenderTarget", &[0, face]), 0);
    t.with(|guard| {
        let d = parts(guard).unwrap().0;
        assert_eq!((d.core.viewport.width, d.core.viewport.height), (64, 32));
        assert_eq!(d.core.scissor, [0, 0, 64, 32]);
    });
    assert_eq!(t.w.app_release(face), 2);
    assert_eq!(t.w.app_release(face), 1);
    let (imp, iface) = t.surface(usage::RENDERTARGET, true);
    assert_eq!(t.call("SetRenderTarget", &[0, iface]), 0);
    assert!(!t.live(s), "the old target's last count was the binding's");
    assert_eq!(t.w.count(iface), 1);
    assert_eq!(t.holds(imp), Some(1), "com.rs SurfHeld::Implicit");
    let (_, tface) = t.texture();
    assert_eq!(t.call("SetRenderTarget", &[1, tface]), hr::E_NOINTERFACE);
    let (_, dsface) = t.surface(usage::DEPTHSTENCIL, false);
    assert_eq!(t.call("SetRenderTarget", &[1, dsface]), D3DERR_INVALIDCALL);
    assert_eq!(
        t.call("SetDepthStencilSurface", &[iface]),
        D3DERR_INVALIDCALL
    );
    assert_eq!(t.call("SetDepthStencilSurface", &[dsface]), 0);
    assert_eq!(t.call("GetDepthStencilSurface", &[OUT]), 0);
    assert_eq!(t.w.g.peek_u32(OUT), dsface);
    assert_eq!(t.call("SetDepthStencilSurface", &[0]), 0);
    assert_eq!(t.call("GetDepthStencilSurface", &[OUT]), D3DERR_NOTFOUND);
}

#[test]
fn a_failed_reset_hides_target_0_and_the_depth_stencil() {
    use vmmate_d3d_w64abi::d9;
    let t = T::new();
    let (_, face) = t.surface(usage::RENDERTARGET, false);
    assert_eq!(t.call("SetRenderTarget", &[0, face]), 0);
    t.poke(BLOCK + d9::FS_STATE, &[FS_STATE_FAILED]);
    assert_eq!(t.call("GetRenderTarget", &[0, OUT]), D3DERR_INVALIDCALL);
    t.poke(BLOCK + d9::FS_SEQ, &[1]);
    assert_eq!(
        t.call("GetRenderTarget", &[0, OUT]),
        0,
        "an odd sequence reads as unknown"
    );
}

#[test]
fn objects_of_another_kind_or_device_are_refused() {
    let t = T::new();
    let (_, vb) = t.vertex_buffer();
    let (_, tex) = t.texture();
    assert_eq!(t.call("SetTexture", &[0, vb]), D3DERR_INVALIDCALL);
    assert_eq!(
        t.call("SetStreamSource", &[0, tex, 0, 16]),
        hr::E_NOINTERFACE
    );
    assert_eq!(t.call("SetIndices", &[vb]), hr::E_NOINTERFACE);
    assert_eq!(t.call("SetVertexDeclaration", &[tex]), hr::E_NOINTERFACE);
    assert_eq!(t.call("SetVertexShader", &[tex]), D3DERR_INVALIDCALL);
    assert_eq!(
        t.call("SetStreamSource", &[0, 0x1234_5670, 0, 16]),
        hr::E_INVALIDARG,
        "mixed modes (§4 item 2)"
    );
    let other = t.w.create(0x16_0000, false, params()).unwrap();
    let (_, otex) = {
        let mut guard = t.w.t.lock(t.w.t.peek(other.device).unwrap().domain);
        let dom = guard.handle();
        let (d, mut objs) = parts(&mut guard).unwrap();
        let slab = d.slab.clone();
        let img = t.image(ImageKind::Texture, 0);
        new_object(
            &t.w.g,
            &slab,
            &mut objs,
            dom,
            Kind::Texture9,
            Obj9::Texture(Box::new(Tex9::new(img))),
        )
        .unwrap()
    };
    assert_eq!(
        t.call("SetTexture", &[0, otex]),
        D3DERR_INVALIDCALL,
        "another device's texture: com.rs's registry answer for a pointer it cannot bind"
    );
    assert_eq!(t.call("SetIndices", &[otex]), hr::E_INVALIDARG);
}

#[test]
fn streams_keep_their_offset_when_unbound_and_hand_out_the_buffer() {
    let t = T::new();
    let (vb, face) = t.vertex_buffer();
    assert_eq!(t.call("SetStreamSource", &[2, face, 32, 16]), 0);
    assert_eq!(t.holds(vb), Some(1));
    assert_eq!(t.call("GetStreamSource", &[2, OUT, OUT2, OUT3]), 0);
    assert_eq!(
        (
            t.w.g.peek_u32(OUT),
            t.w.g.peek_u32(OUT2),
            t.w.g.peek_u32(OUT3)
        ),
        (face, 32, 16)
    );
    assert_eq!(t.w.count(face), 2);
    assert_eq!(t.call("SetStreamSource", &[2, 0, 0, 0]), 0);
    assert_eq!(t.call("GetStreamSource", &[2, OUT, OUT2, OUT3]), 0);
    assert_eq!(
        (
            t.w.g.peek_u32(OUT),
            t.w.g.peek_u32(OUT2),
            t.w.g.peek_u32(OUT3)
        ),
        (0, 32, 16)
    );
    assert_eq!(t.holds(vb), Some(0));
}

#[test]
fn an_fvf_declaration_is_handed_out_as_a_new_object() {
    let t = T::new();
    assert_eq!(t.call("SetFVF", &[0x002]), 0);
    assert_eq!(t.call("GetFVF", &[OUT]), 0);
    assert_eq!(t.w.g.peek_u32(OUT), 0x002);
    assert_eq!(t.call("GetVertexDeclaration", &[OUT]), 0);
    let face = t.w.g.peek_u32(OUT);
    let (h, p) = t.w.t.resolve(&t.w.g, face).unwrap();
    assert_eq!(p.kind, Kind::VertexDeclaration9);
    assert_eq!(t.w.count(face), 1);
    assert_eq!(t.call("SetVertexDeclaration", &[face]), 0);
    assert_eq!(t.holds(h), Some(1));
    assert_eq!(t.call("GetVertexDeclaration", &[OUT2]), 0);
    assert_eq!(t.w.g.peek_u32(OUT2), face, "the bound object now");
    assert_eq!(t.call("SetFVF", &[0x102]), 0);
    assert_eq!(
        t.holds(h),
        Some(0),
        "SetFVF drops the declaration's binding"
    );
}

#[test]
fn a_set_while_recording_goes_to_the_recording_and_holds_its_objects() {
    let t = T::new();
    let before = t.with(|guard| *parts(guard).unwrap().0.core.rs.get(7).unwrap());
    t.with(|guard| parts(guard).unwrap().0.recording = Some(Default::default()));
    assert_eq!(t.call("SetRenderState", &[7, before ^ 1]), 0);
    let (tex, face) = t.texture();
    assert_eq!(t.call("SetTexture", &[3, face]), 0);
    assert_eq!(t.call("SetTransform", &[256, 0]), D3DERR_INVALIDCALL);
    t.with(|guard| {
        let d = parts(guard).unwrap().0;
        assert_eq!(
            *d.core.rs.get(7).unwrap(),
            before,
            "SB-13: the device does not change"
        );
        assert!(d.bound.textures[3].is_none());
        let r = d.recording.as_ref().unwrap();
        assert!(
            r.states
                .iter()
                .any(|(k, v)| *k == Key::Rs(7) && matches!(v, Val::U(x) if *x == before ^ 1))
        );
        assert!(
            r.states.iter().any(|(k, _)| *k == Key::Transform(256)),
            "a refused set records the current value, as com.rs does"
        );
    });
    assert_eq!(t.holds(tex), Some(1), "the recording's hold");
    assert_eq!(t.w.app_release(face), 0);
    assert!(t.live(tex));
    let mut guard = t.w.t.lock(t.w.t.peek(t.dev).unwrap().domain);
    with_holds(&t.w.g, &mut guard, |d, _| d.recording = None).unwrap();
    drop(guard);
    assert!(!t.live(tex), "the recording's end drops its holds");
}

#[test]
fn unbinding_while_a_release_is_pending_waits_for_the_crossing() {
    let t = T::new();
    let device = t.w.count(t.face);
    for rebind in [false, true] {
        let (tex, face) = t.texture();
        assert_eq!(t.call("SetTexture", &[0, face]), 0);
        let left = t.w.app_release_and(face, || {
            assert_eq!(t.call("SetTexture", &[0, 0]), 0);
            assert!(t.live(tex));
            if rebind {
                assert_eq!(t.call("SetTexture", &[1, face]), 0);
            }
        });
        assert_eq!(left, 0);
        assert_eq!(t.live(tex), rebind);
        assert_eq!(t.w.count(t.face), device);
        if rebind {
            assert_eq!(t.call("GetTexture", &[1, OUT]), 0);
            assert_eq!(t.w.g.peek_u32(OUT), face);
            assert_eq!(t.w.app_release(face), 0);
            assert_eq!(t.call("SetTexture", &[1, 0]), 0);
            assert!(!t.live(tex));
            assert_eq!(t.w.count(t.face), device);
        }
    }
}
