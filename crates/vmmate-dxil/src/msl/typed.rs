//! Typed buffers on the address path and SM 6.6 64-bit atomics (docs/designs/b3-dx12-ue5.md §11).
//!
//! - **Typed buffers (hybrid).** A heap record of a typed buffer view names a texture buffer
//!   (bytes 24-31) when Metal could make one, and always the view's address (0-7) and size in
//!   bytes (8-11). When Metal could not (more than 2^28 texels, or a FirstElement offset not
//!   aligned to `minimumTextureBufferAlignment`) the executor writes the view's DXGI format into
//!   bytes 12-15 and the texture is a zero one. Typed loads, stores and 32-bit atomics through a
//!   heap record test that word: nonzero decodes / encodes the texel at the address
//!   (`vmm_tb_*`, one copy per module), zero keeps the texture buffer (hardware conversion).
//!   [`TYPED_ADDRESS_FORMATS`] lists the formats the helpers know; the executor takes the
//!   address path only for those.
//! - **64-bit atomics.** Metal has only unsigned `atomic_max` / `atomic_min` on `ulong`, with no
//!   result, on device memory and on `texture<ulong>` over RG32Uint (Apple9, or Apple8 + Mac2;
//!   probed 2026-11-03). DXIL UMin / UMax with an unused result lower to those; every other
//!   64-bit atomic is refused by a named class (the refusal census ranks them).

use super::res::{Handle, decl_scalar, is_wide, texture_type};
use super::{Gen, Result, malformed, unsupported};
use crate::ir::ValueId;
use crate::meta::ResKind;

/// A UAV texture record's bytes 12-15 when its view is RG32Uint with ShaderAtomic usage
/// (vmmate-gpu dheap.rs): the only records a heap-indexed 64-bit texture atomic uses ('TA64').
pub const REC_ATOMIC64_TEXTURE: u32 = 0x3436_4154;

/// DXGI formats the address-path helpers decode and encode (`vmm_tb_bpp` is nonzero for exactly
/// these). The executor writes a format into a record's bytes 12-15 only if it is listed here.
pub const TYPED_ADDRESS_FORMATS: &[u32] = &[
    2, 3, 4, // R32G32B32A32 FLOAT UINT SINT
    6, 7, 8, // R32G32B32 FLOAT UINT SINT
    10, 11, 12, 13, 14, // R16G16B16A16 FLOAT UNORM UINT SNORM SINT
    16, 17, 18, // R32G32 FLOAT UINT SINT
    24, 25, // R10G10B10A2 UNORM UINT
    26, // R11G11B10_FLOAT
    28, 30, 31, 32, // R8G8B8A8 UNORM UINT SNORM SINT
    34, 35, 36, 37, 38, // R16G16 FLOAT UNORM UINT SNORM SINT
    41, 42, 43, // R32 FLOAT UINT SINT
    49, 50, 51, 52, // R8G8 UNORM UINT SNORM SINT
    54, 56, 57, 58, 59, // R16 FLOAT UNORM UINT SNORM SINT
    61, 62, 63, 64, // R8 UNORM UINT SNORM SINT
    65, // A8_UNORM
    87, // B8G8R8A8_UNORM
];

/// The (lo, hi) DXIL pair of a 64-bit texel read through a `ulong` declaration.
pub(super) const VMM_WIDE: &str =
    "static inline uint4 vmm_wide(ulong4 v) { return uint4(uint(v.x), uint(v.x >> 32), 0u, 0u); }";

/// Bytes per texel of an address-path format, 0 for any other (reads 0, writes nothing).
const TB_COMMON: &str = r#"static inline uint vmm_tb_bpp(uint f) {
    switch (f) {
    case 2u: case 3u: case 4u: return 16u;
    case 6u: case 7u: case 8u: return 12u;
    case 10u: case 11u: case 12u: case 13u: case 14u: case 16u: case 17u: case 18u: return 8u;
    case 24u: case 25u: case 26u: case 28u: case 30u: case 31u: case 32u: case 34u: case 35u:
    case 36u: case 37u: case 38u: case 41u: case 42u: case 43u: case 87u: return 4u;
    case 49u: case 50u: case 51u: case 52u: case 54u: case 56u: case 57u: case 58u: case 59u: return 2u;
    case 61u: case 62u: case 63u: case 64u: case 65u: return 1u;
    default: return 0u;
    }
}
static inline uint4 vmm_tb_words(device uchar *p, uint b) {
    if (b >= 4u) { device uint *w = (device uint *)p; return uint4(w[0], b > 4u ? w[1] : 0u, b > 8u ? w[2] : 0u, b > 12u ? w[3] : 0u); }
    if (b == 2u) { return uint4(uint(*(device ushort *)p), 0u, 0u, 0u); }
    return uint4(uint(*p), 0u, 0u, 0u);
}
static inline void vmm_tb_wr(device uchar *p, uint b, uint4 w) {
    if (b >= 4u) { device uint *q = (device uint *)p; q[0] = w.x; if (b > 4u) { q[1] = w.y; } if (b > 8u) { q[2] = w.z; } if (b > 12u) { q[3] = w.w; } }
    else if (b == 2u) { *(device ushort *)p = ushort(w.x); }
    else { *p = uchar(w.x); }
}
static inline float vmm_tb_f11(uint v) { return float(as_type<half>(ushort(v))); }
static inline uint vmm_tb_h11(float x, uint drop) { return uint(as_type<ushort>(half(max(x, 0.0f)))) >> drop; }"#;

/// Integer texels (sint sign-extended), D3D's (0, 0, 0, 1) for missing components.
const TB_LDU: &str = r#"static inline uint4 vmm_tb_ldu(device uchar *va, uint size, uint f, uint i) {
    uint b = vmm_tb_bpp(f);
    if (b == 0u || i >= size / b) { return uint4(0u); }
    uint4 w = vmm_tb_words(va + ulong(i) * ulong(b), b);
    int4 s = as_type<int4>(w);
    switch (f) {
    case 3u: case 4u: return w;
    case 7u: case 8u: return uint4(w.xyz, 1u);
    case 12u: return uint4(extract_bits(w.x, 0u, 16u), extract_bits(w.x, 16u, 16u), extract_bits(w.y, 0u, 16u), extract_bits(w.y, 16u, 16u));
    case 14u: return as_type<uint4>(int4(extract_bits(s.x, 0u, 16u), extract_bits(s.x, 16u, 16u), extract_bits(s.y, 0u, 16u), extract_bits(s.y, 16u, 16u)));
    case 17u: case 18u: return uint4(w.xy, 0u, 1u);
    case 25u: return uint4(extract_bits(w.x, 0u, 10u), extract_bits(w.x, 10u, 10u), extract_bits(w.x, 20u, 10u), extract_bits(w.x, 30u, 2u));
    case 30u: return uint4(extract_bits(w.x, 0u, 8u), extract_bits(w.x, 8u, 8u), extract_bits(w.x, 16u, 8u), extract_bits(w.x, 24u, 8u));
    case 32u: return as_type<uint4>(int4(extract_bits(s.x, 0u, 8u), extract_bits(s.x, 8u, 8u), extract_bits(s.x, 16u, 8u), extract_bits(s.x, 24u, 8u)));
    case 36u: return uint4(extract_bits(w.x, 0u, 16u), extract_bits(w.x, 16u, 16u), 0u, 1u);
    case 38u: return as_type<uint4>(int4(extract_bits(s.x, 0u, 16u), extract_bits(s.x, 16u, 16u), 0, 1));
    case 42u: case 43u: case 57u: case 62u: return uint4(w.x, 0u, 0u, 1u);
    case 50u: return uint4(extract_bits(w.x, 0u, 8u), extract_bits(w.x, 8u, 8u), 0u, 1u);
    case 52u: return as_type<uint4>(int4(extract_bits(s.x, 0u, 8u), extract_bits(s.x, 8u, 8u), 0, 1));
    case 59u: return as_type<uint4>(int4(extract_bits(s.x, 0u, 16u), 0, 0, 1));
    case 64u: return as_type<uint4>(int4(extract_bits(s.x, 0u, 8u), 0, 0, 1));
    default: return uint4(0u);
    }
}"#;

/// Float / unorm / snorm texels, D3D's (0, 0, 0, 1) for missing components.
const TB_LDF: &str = r#"static inline float4 vmm_tb_ldf(device uchar *va, uint size, uint f, uint i) {
    uint b = vmm_tb_bpp(f);
    if (b == 0u || i >= size / b) { return float4(0.0f); }
    uint4 w = vmm_tb_words(va + ulong(i) * ulong(b), b);
    switch (f) {
    case 2u: return as_type<float4>(w);
    case 6u: return float4(as_type<float>(w.x), as_type<float>(w.y), as_type<float>(w.z), 1.0f);
    case 10u: return float4(as_type<half4>(w.xy));
    case 11u: return float4(unpack_unorm2x16_to_float(w.x), unpack_unorm2x16_to_float(w.y));
    case 13u: return float4(unpack_snorm2x16_to_float(w.x), unpack_snorm2x16_to_float(w.y));
    case 16u: return float4(as_type<float>(w.x), as_type<float>(w.y), 0.0f, 1.0f);
    case 24u: return unpack_unorm10a2_to_float(w.x);
    case 26u: return float4(vmm_tb_f11(extract_bits(w.x, 0u, 11u) << 4), vmm_tb_f11(extract_bits(w.x, 11u, 11u) << 4), vmm_tb_f11(extract_bits(w.x, 22u, 10u) << 5), 1.0f);
    case 28u: return unpack_unorm4x8_to_float(w.x);
    case 31u: return unpack_snorm4x8_to_float(w.x);
    case 34u: return float4(float2(as_type<half2>(w.x)), 0.0f, 1.0f);
    case 35u: return float4(unpack_unorm2x16_to_float(w.x), 0.0f, 1.0f);
    case 37u: return float4(unpack_snorm2x16_to_float(w.x), 0.0f, 1.0f);
    case 41u: return float4(as_type<float>(w.x), 0.0f, 0.0f, 1.0f);
    case 49u: return float4(unpack_unorm4x8_to_float(w.x).xy, 0.0f, 1.0f);
    case 51u: return float4(unpack_snorm4x8_to_float(w.x).xy, 0.0f, 1.0f);
    case 54u: return float4(float(as_type<half>(ushort(w.x))), 0.0f, 0.0f, 1.0f);
    case 56u: return float4(float(w.x) / 65535.0f, 0.0f, 0.0f, 1.0f);
    case 58u: return float4(max(float(extract_bits(int(w.x), 0u, 16u)) / 32767.0f, -1.0f), 0.0f, 0.0f, 1.0f);
    case 61u: return float4(float(w.x) / 255.0f, 0.0f, 0.0f, 1.0f);
    case 63u: return float4(max(float(extract_bits(int(w.x), 0u, 8u)) / 127.0f, -1.0f), 0.0f, 0.0f, 1.0f);
    case 65u: return float4(0.0f, 0.0f, 0.0f, float(w.x) / 255.0f);
    case 87u: return unpack_unorm4x8_to_float(w.x).zyxw;
    default: return float4(0.0f);
    }
}"#;

/// Integer stores, clamped to the format's range as D3D typed UAV stores are.
const TB_STU: &str = r#"static inline void vmm_tb_stu(device uchar *va, uint size, uint f, uint i, uint4 v) {
    uint b = vmm_tb_bpp(f);
    if (b == 0u || i >= size / b) { return; }
    int4 s = as_type<int4>(v);
    uint4 w = uint4(0u);
    switch (f) {
    case 3u: case 4u: case 7u: case 8u: case 17u: case 18u: case 42u: case 43u: w = v; break;
    case 12u: { uint4 c = min(v, uint4(0xFFFFu)); w = uint4(c.x | (c.y << 16), c.z | (c.w << 16), 0u, 0u); break; }
    case 14u: { uint4 c = as_type<uint4>(clamp(s, int4(-32768), int4(32767))) & 0xFFFFu; w = uint4(c.x | (c.y << 16), c.z | (c.w << 16), 0u, 0u); break; }
    case 25u: { uint4 c = min(v, uint4(1023u, 1023u, 1023u, 3u)); w.x = c.x | (c.y << 10) | (c.z << 20) | (c.w << 30); break; }
    case 30u: { uint4 c = min(v, uint4(255u)); w.x = c.x | (c.y << 8) | (c.z << 16) | (c.w << 24); break; }
    case 32u: { uint4 c = as_type<uint4>(clamp(s, int4(-128), int4(127))) & 0xFFu; w.x = c.x | (c.y << 8) | (c.z << 16) | (c.w << 24); break; }
    case 36u: { uint4 c = min(v, uint4(0xFFFFu)); w.x = c.x | (c.y << 16); break; }
    case 38u: { uint4 c = as_type<uint4>(clamp(s, int4(-32768), int4(32767))) & 0xFFFFu; w.x = c.x | (c.y << 16); break; }
    case 50u: { uint4 c = min(v, uint4(255u)); w.x = c.x | (c.y << 8); break; }
    case 52u: { uint4 c = as_type<uint4>(clamp(s, int4(-128), int4(127))) & 0xFFu; w.x = c.x | (c.y << 8); break; }
    case 57u: w.x = min(v.x, 0xFFFFu); break;
    case 59u: w.x = as_type<uint>(clamp(s.x, -32768, 32767)); break;
    case 62u: w.x = min(v.x, 255u); break;
    case 64u: w.x = as_type<uint>(clamp(s.x, -128, 127)); break;
    default: return;
    }
    vmm_tb_wr(va + ulong(i) * ulong(b), b, w);
}"#;

/// Float / unorm / snorm stores.
const TB_STF: &str = r#"static inline void vmm_tb_stf(device uchar *va, uint size, uint f, uint i, float4 v) {
    uint b = vmm_tb_bpp(f);
    if (b == 0u || i >= size / b) { return; }
    uint4 w = uint4(0u);
    switch (f) {
    case 2u: case 6u: case 16u: case 41u: w = as_type<uint4>(v); break;
    case 10u: w.xy = as_type<uint2>(half4(v)); break;
    case 11u: w.x = pack_float_to_unorm2x16(v.xy); w.y = pack_float_to_unorm2x16(v.zw); break;
    case 13u: w.x = pack_float_to_snorm2x16(v.xy); w.y = pack_float_to_snorm2x16(v.zw); break;
    case 24u: w.x = pack_float_to_unorm10a2(v); break;
    case 26u: w.x = (vmm_tb_h11(v.x, 4u) & 0x7FFu) | ((vmm_tb_h11(v.y, 4u) & 0x7FFu) << 11) | ((vmm_tb_h11(v.z, 5u) & 0x3FFu) << 22); break;
    case 28u: w.x = pack_float_to_unorm4x8(v); break;
    case 31u: w.x = pack_float_to_snorm4x8(v); break;
    case 34u: w.x = as_type<uint>(half2(v.xy)); break;
    case 35u: w.x = pack_float_to_unorm2x16(v.xy); break;
    case 37u: w.x = pack_float_to_snorm2x16(v.xy); break;
    case 49u: w.x = pack_float_to_unorm4x8(float4(v.xy, 0.0f, 0.0f)); break;
    case 51u: w.x = pack_float_to_snorm4x8(float4(v.xy, 0.0f, 0.0f)); break;
    case 54u: w.x = uint(as_type<ushort>(half(v.x))); break;
    case 56u: w.x = uint(rint(saturate(v.x) * 65535.0f)); break;
    case 58u: w.x = as_type<uint>(int(rint(clamp(v.x, -1.0f, 1.0f) * 32767.0f))); break;
    case 61u: w.x = uint(rint(saturate(v.x) * 255.0f)); break;
    case 63u: w.x = as_type<uint>(int(rint(clamp(v.x, -1.0f, 1.0f) * 127.0f))); break;
    case 65u: w.x = uint(rint(saturate(v.w) * 255.0f)); break;
    case 87u: w.x = pack_float_to_unorm4x8(v.zyxw); break;
    default: return;
    }
    vmm_tb_wr(va + ulong(i) * ulong(b), b, w);
}"#;

impl Gen<'_> {
    /// The `VmmRecBuf` view of a heap handle's record, None for a bound (slot) handle.
    fn rec_buf(h: &Handle) -> Option<String> {
        h.heap.is_some().then(|| h.heap_rec())
    }

    /// A typed buffer load (`scalar` float / uint / int): texture buffer, or through a heap
    /// record the hybrid of §11.2 (the record's format word picks the address path).
    pub(super) fn typed_buffer_read(&mut self, h: &Handle, i: &str, scalar: &str) -> String {
        let t = &h.expr;
        let tex = format!("({i} < {t}.get_width() ? {t}.read({i}) : {scalar}4(0))");
        let Some(rb) = Self::rec_buf(h) else {
            return tex;
        };
        self.helper(TB_COMMON);
        let addr = if scalar == "float" {
            self.helper(TB_LDF);
            format!("vmm_tb_ldf((device uchar *){rb}.va, {rb}.size, {rb}.stride, {i})")
        } else {
            self.helper(TB_LDU);
            let e = format!("vmm_tb_ldu((device uchar *){rb}.va, {rb}.size, {rb}.stride, {i})");
            if scalar == "int" {
                format!("as_type<int4>({e})")
            } else {
                e
            }
        };
        format!("({rb}.stride != 0u ? {addr} : {tex})")
    }

    /// A typed buffer store of `v4` (a `<scalar>4` expression), hybrid as the load.
    pub(super) fn typed_buffer_write(&mut self, h: &Handle, i: &str, scalar: &str, v4: &str) {
        let t = h.expr.clone();
        let tex = format!("if ({i} < {t}.get_width()) {{ {t}.write({v4}, {i}); }}");
        let Some(rb) = Self::rec_buf(h) else {
            self.line(&tex);
            return;
        };
        self.helper(TB_COMMON);
        let st = if scalar == "float" {
            self.helper(TB_STF);
            format!("vmm_tb_stf((device uchar *){rb}.va, {rb}.size, {rb}.stride, {i}, {v4});")
        } else {
            self.helper(TB_STU);
            format!(
                "vmm_tb_stu((device uchar *){rb}.va, {rb}.size, {rb}.stride, {i}, as_type<uint4>({v4}));"
            )
        };
        self.line(&format!(
            "if ({rb}.stride != 0u) {{ {st} }} else {{ {tex} }}"
        ));
    }

    /// A 32-bit atomic on a typed buffer's heap record in the address path (R32_UINT / SINT
    /// only: other formats are not atomic in D3D): the guard and the `device atomic_<at> *`,
    /// None for a bound handle (texture path only).
    pub(super) fn typed_buffer_atomic_ptr(
        h: &Handle,
        i: &str,
        at: &str,
    ) -> Option<(String, String)> {
        let rb = Self::rec_buf(h)?;
        Some((
            format!(
                "({rb}.stride == 42u || {rb}.stride == 43u) && ulong({i}) * 4ul + 4ul <= ulong({rb}.size)"
            ),
            format!("(device atomic_{at} *)&{rb}.va[{i}]"),
        ))
    }

    /// `atomicBinOp.i64` / `atomicCompareExchange.i64` (§11.2 item 1).
    pub(super) fn atomic64(
        &mut self,
        r: Option<ValueId>,
        ty: crate::ir::TypeId,
        h: &Handle,
        aop: Option<i64>,
        coords: [ValueId; 3],
        v0: ValueId,
    ) -> Result<()> {
        let f = match aop {
            Some(6) => "min",
            Some(7) => "max",
            Some(4) | Some(5) => return unsupported("64-bit signed atomic min/max"),
            Some(0) => return unsupported("64-bit atomic add"),
            Some(1) | Some(2) | Some(3) => return unsupported("64-bit atomic and/or/xor"),
            Some(8) => return unsupported("64-bit atomic exchange"),
            None => return unsupported("64-bit atomic compare-exchange"),
            _ => return malformed("atomic op"),
        };
        if let Some(r) = r {
            if self.is_used(r) {
                return unsupported("64-bit atomic with a used result");
            }
            let name = self.def(r, ty)?;
            self.line(&format!("{name} = 0ul;"));
        }
        let v = format!("ulong({})", self.val(v0)?);
        match h.kind {
            ResKind::RawBuffer | ResKind::StructuredBuffer => {
                let i = self.val(coords[0])?;
                let addr = if h.kind == ResKind::StructuredBuffer {
                    let o = if self.is_undef(coords[1]) {
                        "0u".to_string()
                    } else {
                        self.val(coords[1])?
                    };
                    format!(
                        "(static_cast<ulong>(uint({i})) * {}ul + static_cast<ulong>(uint({o})))",
                        h.stride
                    )
                } else {
                    format!("static_cast<ulong>(uint({i}))")
                };
                let bytes = self.buffer_bytes(h);
                let b = &h.expr;
                // the absolute address must be 8-byte aligned (a view or root descriptor may
                // start at any 4-byte offset; a misaligned ulong atomic is a GPU fault, which
                // the shared GPU host must never take: review b3b MED-2)
                self.line(&format!(
                    "{{ auto vmm_p64 = &{b}[uint({addr} >> 2)]; if ({addr} + 8ul <= ulong({bytes}) && (reinterpret_cast<ulong>(vmm_p64) & 7ul) == 0ul) {{ atomic_{f}_explicit((device atomic_ulong *)vmm_p64, {v}, memory_order_relaxed); }} }}"
                ));
            }
            ResKind::TypedBuffer => {
                let Some(rb) = Self::rec_buf(h) else {
                    return unsupported("64-bit atomics on a slot-model typed buffer");
                };
                let i = format!("uint({})", self.val(coords[0])?);
                // an R32G32_UINT view (the address path's format word 17, or 0: its texture
                // buffer), in bounds, at an 8-byte aligned absolute address (MED-2)
                self.line(&format!(
                    "{{ auto vmm_p64 = &{rb}.va[{i} * 2u]; if (({rb}.stride == 17u || {rb}.stride == 0u) && ulong({i}) * 8ul + 8ul <= ulong({rb}.size) && (reinterpret_cast<ulong>(vmm_p64) & 7ul) == 0ul) {{ atomic_{f}_explicit((device atomic_ulong *)vmm_p64, {v}, memory_order_relaxed); }} }}"
                ));
            }
            ResKind::Texture1D
            | ResKind::Texture2D
            | ResKind::Texture2DArray
            | ResKind::Texture3D
            | ResKind::Texture1DArray => {
                let mut tag = None;
                let wide = match &h.heap {
                    // a record holds a resource ID: its `ulong` view is the same texture, used
                    // only when the record says the view is RG32Uint with ShaderAtomic usage
                    // (REC_ATOMIC64_TEXTURE in bytes 12-15; review b3b MED-3)
                    Some((heap, idx)) => {
                        let ty = texture_type(h.kind, "ulong", false, "access::read_write")?;
                        let rec = self.tex_record(&ty);
                        tag = Some(format!(
                            "{}.stride == {REC_ATOMIC64_TEXTURE}u",
                            h.heap_rec()
                        ));
                        Handle {
                            expr: format!("((device const {rec} *){heap})[{idx}].t"),
                            ..h.clone()
                        }
                    }
                    // a bound (slot-model) UAV: its declaration is `texture<ulong>` only where
                    // the GPU process allows ulong atomics (meta::narrow_atomic64), and D3D
                    // requires an R32G32_UINT view there; a view of another format bound to it
                    // is application UB we accept, like other bindless type mismatches (the
                    // executor gives ShaderAtomic usage only to RG32Uint textures)
                    None if is_wide(h.kind, h.comp) => h.clone(),
                    None => {
                        return unsupported(
                            "64-bit atomics on a texture without the Atomic64Use tag",
                        );
                    }
                };
                debug_assert!(h.heap.is_some() || decl_scalar(h.kind, h.comp) == "ulong");
                let (coord, slice, cond) = self.int_coords(&wide, &coords)?;
                let mut cond = cond.replace("{lod}", "");
                if let Some(t) = tag {
                    cond = format!("({t}) && ({cond})");
                }
                let mut a = vec![coord];
                if let Some(s) = slice {
                    a.push(s);
                }
                a.push(v);
                self.line(&format!(
                    "if ({cond}) {{ {}.atomic_{f}({}); }}",
                    wide.expr,
                    a.join(", ")
                ));
            }
            k => return unsupported(format!("64-bit atomics on a {k:?}")),
        }
        Ok(())
    }
}
