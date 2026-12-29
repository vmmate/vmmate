//! HLSL of the built-in passes and the vertex shader each pixel shader gets.
//!
//! The D2D effect-shader contract (d2d1effecthelpers.hlsli): a pixel shader reads
//! SV_POSITION, SCENE_POSITION (xy = the output pixel's scene position) and per input N
//! TEXCOORDN (xy = the same scene point in input N's texture, uv; zw = one texel in uv),
//! samples InputTextureN at tN with InputSamplerN at sN, and has its constants at b0.
//! Direct3D 11 links a pixel shader's inputs to the vertex shader's outputs by register, so
//! the vertex shader is generated from the pixel shader's input signature (one variant per
//! signature, cached by [`vs_key`]).
//!
//! Vertex constants (b0): c[0] = output rect (l, t, w, h); c[1 + N] = input N's texture
//! rect (l, t, w, h). Four vertices, a strip, no input layout (SV_VertexID).

use vmmate_dxbc::SigElement;

/// What a pixel-shader input register carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Slot {
    Position,
    Scene,
    Tex(u32),
    /// Anything else (or a register gap): zero.
    Zero,
}

/// Inputs the VS constant buffer describes (and the most a draw node may have here).
pub const MAX_INPUTS: usize = 8;

/// The slots of a pixel shader input signature, by register. None when two elements share
/// a register (packed float2s: not D2D's helper layout) or a register is out of range.
pub fn slots(sig: &[SigElement]) -> Option<Vec<Slot>> {
    let mut regs: Vec<Option<Slot>> = Vec::new();
    for e in sig {
        let r = e.register as usize;
        if r >= 32 {
            return None;
        }
        if regs.len() <= r {
            regs.resize(r + 1, None);
        }
        if regs[r].is_some() {
            return None;
        }
        let s = if e.system_value == 1 || e.semantic.eq_ignore_ascii_case("SV_Position") {
            Slot::Position
        } else if e.semantic.eq_ignore_ascii_case("SCENE_POSITION") {
            Slot::Scene
        } else if e.semantic.eq_ignore_ascii_case("TEXCOORD")
            && (e.semantic_index as usize) < MAX_INPUTS
        {
            Slot::Tex(e.semantic_index)
        } else {
            Slot::Zero
        };
        regs[r] = Some(s);
    }
    Some(regs.into_iter().map(|s| s.unwrap_or(Slot::Zero)).collect())
}

const SLOT_POSITION: u32 = u32::MAX;
const SLOT_SCENE: u32 = u32::MAX - 1;
const SLOT_ZERO: u32 = u32::MAX - 2;

/// The slots as bytes, kept as private data on the pixel shader: a header word with the slot
/// count, then one little-endian u32 per slot. The header keeps the blob non-empty, since
/// SetPrivateData with size 0 deletes the data (a shader without inputs must still have a layout).
pub fn encode_slots(slots: &[Slot]) -> Vec<u8> {
    (slots.len() as u32)
        .to_le_bytes()
        .into_iter()
        .chain(slots.iter().flat_map(|s| {
            match s {
                Slot::Position => SLOT_POSITION,
                Slot::Scene => SLOT_SCENE,
                Slot::Zero => SLOT_ZERO,
                Slot::Tex(n) => *n,
            }
            .to_le_bytes()
        }))
        .collect()
}

/// [`encode_slots`] back; None for a malformed blob.
pub fn decode_slots(b: &[u8]) -> Option<Vec<Slot>> {
    let (words, rest) = b.as_chunks::<4>();
    let (count, words) = words.split_first()?;
    if !rest.is_empty() || words.len() > 32 || u32::from_le_bytes(*count) as usize != words.len() {
        return None;
    }
    words
        .iter()
        .map(|c| {
            Some(match u32::from_le_bytes(*c) {
                SLOT_POSITION => Slot::Position,
                SLOT_SCENE => Slot::Scene,
                SLOT_ZERO => Slot::Zero,
                n if (n as usize) < MAX_INPUTS => Slot::Tex(n),
                _ => return None,
            })
        })
        .collect()
}

pub fn vs_key(slots: &[Slot]) -> String {
    slots
        .iter()
        .map(|s| match s {
            Slot::Position => "P".to_string(),
            Slot::Scene => "S".to_string(),
            Slot::Tex(n) => format!("T{n}"),
            Slot::Zero => "0".to_string(),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The vertex shader feeding a pixel shader with these input slots.
pub fn vs_source(slots: &[Slot]) -> String {
    let mut decl = String::new();
    let mut body = String::new();
    let mut has_pos = false;
    for (i, s) in slots.iter().enumerate() {
        let (sem, val) = match s {
            Slot::Position => {
                has_pos = true;
                (
                    "SV_POSITION".to_string(),
                    "float4(c.x * 2.0 - 1.0, 1.0 - c.y * 2.0, 0.0, 1.0)".to_string(),
                )
            }
            Slot::Scene => (
                "SCENE_POSITION".to_string(),
                "float4(p, 0.0, 0.0)".to_string(),
            ),
            Slot::Tex(n) => (
                format!("TEXCOORD{n}"),
                format!(
                    "float4((p - r[{}].xy) / r[{}].zw, 1.0 / r[{}].zw)",
                    n + 1,
                    n + 1,
                    n + 1
                ),
            ),
            Slot::Zero => (
                format!("VMM_UNUSED{i}"),
                "float4(0.0, 0.0, 0.0, 0.0)".to_string(),
            ),
        };
        decl.push_str(&format!("    float4 o{i} : {sem};\n"));
        body.push_str(&format!("    o.o{i} = {val};\n"));
    }
    if !has_pos {
        let i = slots.len();
        decl.push_str(&format!("    float4 o{i} : SV_POSITION;\n"));
        body.push_str(&format!(
            "    o.o{i} = float4(c.x * 2.0 - 1.0, 1.0 - c.y * 2.0, 0.0, 1.0);\n"
        ));
    }
    format!(
        "cbuffer V : register(b0) {{ float4 r[{n}]; }};\n\
         struct VO {{\n{decl}}};\n\
         VO main(uint id : SV_VertexID) {{\n\
         \x20   float2 c = float2((float)(id & 1u), (float)(id >> 1));\n\
         \x20   float2 p = r[0].xy + c * r[0].zw;\n\
         \x20   VO o;\n{body}    return o;\n}}\n",
        n = MAX_INPUTS + 1
    )
}

/// The built-in passes (pixel shaders, all with the helper signature for two inputs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Builtin {
    /// t0 inside the scene rect c[0] (l, t, r, b), else transparent.
    Copy,
    /// c[0].
    Flood,
    /// rows c[0..5], c[5] = (unpremultiply input, clamp, premultiply output, transfer:
    /// 0 none, 1 sRGB -> linear, 2 linear -> sRGB, on straight colour before the matrix).
    Matrix,
    /// src t1 over dst t0: c[0] = factors, c[1].x = saturate.
    Composite,
    /// c[0] = (uv step x, y, taps, hard), c[1] = uv clamp (min xy, max xy), weights c[2 + k].x.
    Blur,
    /// q = (dot(p, c[0].xy) + c[0].z, dot(p, c[1].xy) + c[1].z), uv = (q - c[2].xy) * c[2].zw,
    /// c[3].x = nearest.
    Affine,
}

/// Largest blur constant buffer: 2 + 255 taps.
pub const BLUR_CB_VEC4: usize = 2 + 255;

const PS_HEAD: &str = "cbuffer P : register(b0) { float4 c[257]; };\n\
Texture2D t0 : register(t0);\nTexture2D t1 : register(t1);\n\
SamplerState sb : register(s0);\nSamplerState sc : register(s1);\nSamplerState sp : register(s2);\n\
struct I { float4 pos : SV_POSITION; float4 scene : SCENE_POSITION; float4 uv0 : TEXCOORD0; float4 uv1 : TEXCOORD1; };\n";

pub fn ps_source(b: Builtin) -> String {
    let body = match b {
        Builtin::Copy => {
            "float2 s = i.scene.xy;\n\
             if (s.x < c[0].x || s.y < c[0].y || s.x >= c[0].z || s.y >= c[0].w) return float4(0, 0, 0, 0);\n\
             return t0.SampleLevel(sb, i.uv0.xy, 0);"
        }
        Builtin::Flood => "return c[0];",
        Builtin::Matrix => {
            "float4 p = t0.SampleLevel(sb, i.uv0.xy, 0);\n\
             float4 s = p;\n\
             if (c[5].x > 0.0 && p.a > 0.0) s.rgb = p.rgb / p.a;\n\
             float3 m = abs(s.rgb);\n\
             if (c[5].w == 1.0) s.rgb = sign(s.rgb) * (m <= 0.04045 ? m / 12.92 : pow((m + 0.055) / 1.055, 2.4));\n\
             if (c[5].w == 2.0) s.rgb = sign(s.rgb) * (m <= 0.0031308 ? m * 12.92 : 1.055 * pow(m, 1.0 / 2.4) - 0.055);\n\
             float4 o = s.r * c[0] + s.g * c[1] + s.b * c[2] + s.a * c[3] + c[4];\n\
             if (c[5].y > 0.0) o = saturate(o);\n\
             if (c[5].z > 0.0) { o.a = saturate(o.a); o.rgb = o.rgb * o.a; }\n\
             return o;"
        }
        Builtin::Composite => {
            "float4 d = t0.SampleLevel(sb, i.uv0.xy, 0);\n\
             float4 s = t1.SampleLevel(sb, i.uv1.xy, 0);\n\
             float4 o = s * (c[0].x + c[0].y * d.a) + d * (c[0].z + c[0].w * s.a);\n\
             if (c[1].x > 0.0) o = min(o, float4(1, 1, 1, 1));\n\
             return o;"
        }
        Builtin::Blur => {
            "float4 o = float4(0, 0, 0, 0);\n\
             int n = (int)c[0].z;\n\
             float h = (float)((n - 1) / 2);\n\
             [loop] for (int k = 0; k < 255; k++) {\n\
             \x20   if (k >= n) break;\n\
             \x20   float2 uv = i.uv0.xy + c[0].xy * ((float)k - h);\n\
             \x20   float4 v;\n\
             \x20   if (c[0].w > 0.0) v = t0.SampleLevel(sc, clamp(uv, c[1].xy, c[1].zw), 0);\n\
             \x20   else v = t0.SampleLevel(sb, uv, 0);\n\
             \x20   o += c[2 + k].x * v;\n\
             }\n\
             return o;"
        }
        Builtin::Affine => {
            "float2 p = i.scene.xy;\n\
             float2 q = float2(dot(p, c[0].xy) + c[0].z, dot(p, c[1].xy) + c[1].z);\n\
             float2 uv = (q - c[2].xy) * c[2].zw;\n\
             if (c[3].x > 0.0) return t0.SampleLevel(sp, uv, 0);\n\
             return t0.SampleLevel(sb, uv, 0);"
        }
    };
    format!("{PS_HEAD}float4 main(I i) : SV_Target {{\n{body}\n}}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_round_trip_as_private_data() {
        let s = vec![
            Slot::Position,
            Slot::Scene,
            Slot::Tex(0),
            Slot::Zero,
            Slot::Tex(7),
        ];
        let b = encode_slots(&s);
        assert_eq!(b.len(), 24);
        assert_eq!(decode_slots(&b), Some(s));
        // no inputs: still one header word (SetPrivateData with size 0 would delete the data)
        assert_eq!(encode_slots(&[]), 0u32.to_le_bytes());
        assert_eq!(decode_slots(&encode_slots(&[])), Some(vec![]));
        assert_eq!(decode_slots(&[]), None);
        assert_eq!(decode_slots(&[1, 2, 3]), None);
        assert_eq!(decode_slots(&[1, 0, 0, 0, 8, 0, 0, 0]), None);
        assert_eq!(decode_slots(&[2, 0, 0, 0, 0, 0, 0, 0]), None);
        let mut big = 33u32.to_le_bytes().to_vec();
        big.extend([0; 33 * 4]);
        assert_eq!(decode_slots(&big), None);
    }

    fn el(sem: &str, idx: u32, reg: u32, sv: u32) -> SigElement {
        SigElement {
            semantic: sem.into(),
            semantic_index: idx,
            system_value: sv,
            component_type: 3,
            register: reg,
            mask: 0xf,
            rw_mask: 0xf,
            stream: 0,
            min_precision: 0,
        }
    }

    #[test]
    fn slots_follow_registers_with_gaps() {
        let sig = [
            el("TEXCOORD", 1, 3, 0),
            el("SV_Position", 0, 0, 1),
            el("TEXCOORD", 0, 1, 0),
        ];
        let s = slots(&sig).unwrap();
        assert_eq!(
            s,
            vec![Slot::Position, Slot::Tex(0), Slot::Zero, Slot::Tex(1)]
        );
        assert_eq!(vs_key(&s), "P,T0,0,T1");
        let src = vs_source(&s);
        assert!(src.contains("float4 o3 : TEXCOORD1;"));
        assert!(src.contains("r[2].xy"));
        assert!(src.contains("VMM_UNUSED2"));
        assert!(slots(&[el("TEXCOORD", 0, 1, 0), el("TEXCOORD", 1, 1, 0)]).is_none());
    }

    #[test]
    fn vs_without_position_appends_it() {
        let src = vs_source(&[Slot::Scene, Slot::Tex(0)]);
        assert!(src.contains("o2 : SV_POSITION"));
    }

    #[test]
    fn builtin_sources_have_an_entry() {
        for b in [
            Builtin::Copy,
            Builtin::Flood,
            Builtin::Matrix,
            Builtin::Composite,
            Builtin::Blur,
            Builtin::Affine,
        ] {
            assert!(ps_source(b).contains("float4 main(I i) : SV_Target"));
        }
    }
}
