//! Fixed-function keys and generated shaders without a GPU: key canonicalization, the
//! constant buffer layout, and every generated shader of a large random sample of states
//! translating to MSL.

use vmmate_d3d9::abi::{Fog, SamplerDim, ff_vs, ps_vmm};
use vmmate_d3d9::ff::d3d::{self, light, rs, ta, top, tss};
use vmmate_d3d9::ff::*;

#[path = "ff_random.rs"]
mod random;
use random::*;

#[test]
fn random_keys_translate_to_msl() {
    let mut g = Rng(0x1234_5678_9abc_def1);
    let dims = [
        SamplerDim::None,
        SamplerDim::Tex2D,
        SamplerDim::Cube,
        SamplerDim::Volume,
    ];
    let fogs = [Fog::None, Fog::Vertex, Fog::Linear, Fog::Exp, Fog::Exp2];
    let mut vs_keys = std::collections::HashSet::new();
    let mut ps_keys = std::collections::HashSet::new();
    for n in 0..3000 {
        let s = random_state(&mut g, &dims);
        let i = s.inputs();
        let vk = vs_key(&i);
        let mut pk = ps_key(&i, g.below(9) as u8, g.pick(&fogs));
        // the device's own key bits: table fog from FOG0.y, missing channels filled
        pk.fog_z = !pk.fog_w && g.below(2) == 0;
        pk.fill = g.below(1 << 16) as u16;
        if vs_keys.insert(vk) {
            let bytes = vs(&vk);
            let t = vmmate_dxbc::msl::translate(&bytes)
                .unwrap_or_else(|e| panic!("vs #{n} {vk:?}: {e}"));
            assert_eq!(t.inputs.len(), vk.inputs().len());
        }
        if ps_keys.insert(pk) {
            let bytes = ps(&pk);
            vmmate_dxbc::msl::translate(&bytes).unwrap_or_else(|e| panic!("ps #{n} {pk:?}: {e}"));
        }
        assert_eq!(vs_constants(&i).len(), ff_vs::SIZE as usize);
    }
    eprintln!(
        "{} vertex keys, {} pixel keys",
        vs_keys.len(),
        ps_keys.len()
    );
    assert!(vs_keys.len() > 500 && ps_keys.len() > 1000);
}

fn base() -> State {
    State {
        rs: d3d::default_render_states(),
        tss: d3d::default_stage_states(),
        vertex: VertexInputs {
            position: Position::Xyz,
            diffuse: true,
            texcoords: [2, 0, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        },
        textures: [SamplerDim::None; 8],
        transforms: Transforms::default(),
        material: Material::default(),
        lights: [None; 8],
    }
}

#[test]
fn keys_ignore_states_that_cannot_change_the_output() {
    let mut a = base();
    a.textures[0] = SamplerDim::Tex2D;
    let k = |s: &State| (vs_key(&s.inputs()), ps_key(&s.inputs(), 0, Fog::None));
    let k0 = k(&a);
    // disabled stages' arguments, constants, matrices, material, unused light params
    let mut b = base();
    b.textures[0] = SamplerDim::Tex2D;
    b.tss[2][tss::COLORARG1] = ta::TFACTOR;
    b.tss[1][tss::ALPHAARG2] = ta::SPECULAR;
    b.tss[0][tss::CONSTANT] = 0x1234_5678;
    b.rs[rs::TEXTUREFACTOR] = 7;
    b.transforms.view[3][2] = 5.0;
    b.material.power = 9.0;
    b.textures[3] = SamplerDim::Cube; // after the disabled stage 1
    b.rs[rs::LIGHTING] = 0;
    a.rs[rs::LIGHTING] = 0;
    let k0b = k(&a);
    b.lights[2] = Some(Light {
        ty: light::POINT,
        ..Default::default()
    }); // lighting off
    b.rs[rs::LOCALVIEWER] = 0; // lighting off
    b.tss[0][tss::COLORARG0] = ta::TEMP; // MODULATE does not read arg0
    assert_eq!(k(&b), k0b);
    assert_ne!(k0, k0b); // lighting on vs off differs
    // an alpha arg's ALPHAREPLICATE is a no-op
    let mut c = base();
    c.textures[0] = SamplerDim::Tex2D;
    c.tss[0][tss::ALPHAARG1] = ta::TEXTURE | ta::ALPHAREPLICATE;
    assert_eq!(k(&c).1, k0.1);
    // ALWAYS alpha test is off
    assert_eq!(
        ps_key(&a.inputs(), 8, Fog::None),
        ps_key(&a.inputs(), 0, Fog::None)
    );
}

/// K-4a: ALPHAREPLICATE on an alpha argument is dropped from the key, with or without
/// COMPLEMENT (the device may keep or drop it; this one drops it). On a colour argument it changes
/// the output and stays in the key.
#[test]
fn k4a_alpha_argument_alpha_replicate_is_dropped() {
    let k = |arg: u32, alpha: bool| {
        let mut s = base();
        s.textures[0] = SamplerDim::Tex2D;
        s.tss[0][if alpha {
            tss::ALPHAARG1
        } else {
            tss::COLORARG1
        }] = arg;
        ps_key(&s.inputs(), 0, Fog::None)
    };
    let plain = k(ta::TEXTURE | ta::COMPLEMENT, true);
    let replicated = k(ta::TEXTURE | ta::COMPLEMENT | ta::ALPHAREPLICATE, true);
    assert_eq!(replicated, plain);
    assert_eq!(
        replicated.stages[0].aarg[1],
        (ta::TEXTURE | ta::COMPLEMENT) as u8
    );
    let colour = k(ta::TEXTURE | ta::ALPHAREPLICATE, false);
    assert_eq!(
        colour.stages[0].carg[1],
        (ta::TEXTURE | ta::ALPHAREPLICATE) as u8
    );
    assert_ne!(colour, k(ta::TEXTURE, false));
}

#[test]
fn texture_args_without_a_texture_select_current() {
    let s = base();
    let k = ps_key(&s.inputs(), 0, Fog::None);
    assert_eq!(k.count, 1);
    assert_eq!(k.stages[0].cop, top::SELECTARG1 as u8);
    assert_eq!(
        k.stages[0].carg,
        [ARG_UNUSED, ta::CURRENT as u8, ARG_UNUSED]
    );
    assert_eq!(k.stages[0].tex, SamplerDim::None);
    // SELECTARG2 with arg1 TEXTURE stays valid
    let mut s = base();
    s.tss[0][tss::COLOROP] = top::SELECTARG2;
    let k = ps_key(&s.inputs(), 0, Fog::None);
    assert_eq!(k.stages[0].cop, top::SELECTARG2 as u8);
}

#[test]
fn constants_layout() {
    let mut s = base();
    s.rs[rs::LIGHTING] = 1;
    s.lights[5] = Some(Light {
        ty: light::DIRECTIONAL,
        direction: [0.0, 0.0, 2.0],
        diffuse: [0.5; 4],
        ..Default::default()
    });
    s.lights[1] = Some(Light {
        ty: light::POINT,
        position: [1.0, 2.0, 3.0],
        range: 10.0,
        ..Default::default()
    });
    s.transforms.view[3] = [10.0, 0.0, 0.0, 1.0];
    s.transforms.world[0][0] = 2.0;
    let c = vs_constants(&s.inputs());
    let l = ff_vs::LIGHTS as usize;
    let n = ff_vs::LIGHT_REGISTERS as usize;
    // point first (eye space position), then directional (normalized direction)
    assert_eq!(c[l + 3], [11.0, 2.0, 3.0, 1.0]);
    assert_eq!(c[l + n + 4], [0.0, 0.0, 1.0, 0.0]);
    assert_eq!(c[l + n], [0.5; 4]);
    // normal matrix = inverse transpose: x scaled by 1/2
    assert_eq!(c[ff_vs::NORMAL_MATRIX as usize][0], 0.5);
    assert_eq!(c[ff_vs::WORLD_VIEW as usize], [2.0, 0.0, 0.0, 10.0]);
    let mut p = vec![[0.0f32; 4]; ps_vmm::SIZE as usize];
    s.tss[3][tss::BUMPENVMAT10] = 0.25f32.to_bits();
    s.tss[3][tss::CONSTANT] = 0xff00_ff00;
    ps_constants(&s.inputs(), &mut p);
    assert_eq!(p[ps_vmm::BUMP_MATRIX as usize + 3][2], 0.25);
    assert_eq!(p[ps_vmm::STAGE_CONSTANT as usize + 3], [0.0, 1.0, 0.0, 1.0]);
    assert_eq!(p[ps_vmm::TEXTURE_FACTOR as usize], [1.0; 4]);
}

#[test]
fn from_decl_reads_usages() {
    use vmmate_d3d9::abi::{Semantic, usage};
    let v = VertexInputs::from_decl(&[
        (Semantic::new(usage::POSITIONT, 0), 4),
        (Semantic::new(usage::COLOR, 0), 4),
        (Semantic::new(usage::TEXCOORD, 1), 2),
    ]);
    assert_eq!(v.position, Position::Transformed);
    assert!(v.diffuse && !v.specular);
    assert_eq!(v.texcoords[1], 2);
}
