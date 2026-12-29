//! Sampler states (MTLSamplerState): filtering, addressing, LOD clamps/bias, anisotropy,
//! depth comparison and border colour. Immutable once built, shared across draws.
//!
//! The D3D11 -> Metal mapping lives with the executor; this module takes Metal values.

use crate::{Device, Id, Sel, release};

/// MTLSamplerMinMagFilter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum Filter {
    Nearest = 0,
    Linear = 1,
}

/// MTLSamplerMipFilter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum MipFilter {
    /// Always sample level 0 (the base level of the view).
    NotMipmapped = 0,
    Nearest = 1,
    Linear = 2,
}

/// MTLSamplerAddressMode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum AddressMode {
    ClampToEdge = 0,
    MirrorClampToEdge = 1,
    Repeat = 2,
    MirrorRepeat = 3,
    ClampToZero = 4,
    ClampToBorderColor = 5,
}

/// MTLSamplerBorderColor (Metal has only these three; D3D11 allows any colour).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum BorderColor {
    TransparentBlack = 0,
    OpaqueBlack = 1,
    OpaqueWhite = 2,
}

/// MTLCompareFunction (sampler comparison and depth/stencil tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum CompareFunction {
    Never = 0,
    Less = 1,
    Equal = 2,
    LessEqual = 3,
    Greater = 4,
    NotEqual = 5,
    GreaterEqual = 6,
    Always = 7,
}

/// Everything a sampler state holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SamplerDesc {
    pub min: Filter,
    pub mag: Filter,
    pub mip: MipFilter,
    /// s, t, r.
    pub address: [AddressMode; 3],
    pub border: BorderColor,
    /// 1..=16 (1 = no anisotropic filtering).
    pub max_anisotropy: u32,
    pub lod_min: f32,
    pub lod_max: f32,
    /// Applied only where the OS supports `lodBias` (see [`Sampler::lod_bias_applied`]):
    /// MTLSamplerDescriptor.lodBias is macOS 26+, and vmmate's floor is macOS 27
    /// (vmmate-statusbar `MACOS_FLOOR`, engine/macos-floor.sh), so every supported Mac applies
    /// it and no shader-side bias fallback is kept (platform-defaults, FUNDAMENTALS-FIXES G28).
    /// The selector check stays for a dev run on an older OS.
    pub lod_bias: f32,
    /// Some(f) = a comparison sampler (`sample_compare` against depth textures).
    pub compare: Option<CompareFunction>,
}

impl SamplerDesc {
    /// Every field as bits: equal keys, equal sampler states (a hashable identity, unlike the
    /// floats; -0.0 and 0.0 stay apart, which only costs one more sampler).
    pub fn key(&self) -> [u32; 12] {
        [
            self.min as u32,
            self.mag as u32,
            self.mip as u32,
            self.address[0] as u32,
            self.address[1] as u32,
            self.address[2] as u32,
            self.border as u32,
            self.max_anisotropy,
            self.lod_min.to_bits(),
            self.lod_max.to_bits(),
            self.lod_bias.to_bits(),
            self.compare.map_or(0, |c| c as u32 + 1),
        ]
    }

    /// How far a sampler of `other` is from what this one asks for, for when no new sampler
    /// can be made. A comparison sampler in place of a plain one faults or reads garbage, and
    /// a wrong address mode shows as seams, so those weigh most; LOD and anisotropy are the
    /// cheapest to get wrong.
    pub fn distance(&self, other: &SamplerDesc) -> u32 {
        let mut d = 0;
        if self.compare.is_some() != other.compare.is_some() {
            d += 1 << 20;
        } else if self.compare != other.compare {
            d += 1 << 12;
        }
        for i in 0..3 {
            d += u32::from(self.address[i] != other.address[i]) << 16;
        }
        d += u32::from(self.min != other.min) << 10;
        d += u32::from(self.mag != other.mag) << 10;
        d += u32::from(self.mip != other.mip) << 9;
        d += u32::from(self.border != other.border) << 8;
        d += u32::from(self.max_anisotropy != other.max_anisotropy) << 4;
        d += u32::from(self.lod_min != other.lod_min) << 2;
        d += u32::from(self.lod_max != other.lod_max) << 2;
        d += u32::from(self.lod_bias != other.lod_bias);
        d
    }
}

impl Default for SamplerDesc {
    /// Metal's defaults: nearest, no mips, clamp to edge, LOD 0..FLT_MAX.
    fn default() -> Self {
        SamplerDesc {
            min: Filter::Nearest,
            mag: Filter::Nearest,
            mip: MipFilter::NotMipmapped,
            address: [AddressMode::ClampToEdge; 3],
            border: BorderColor::TransparentBlack,
            max_anisotropy: 1,
            lod_min: 0.0,
            lod_max: f32::MAX,
            lod_bias: 0.0,
            compare: None,
        }
    }
}

/// A sampler state (immutable, thread-safe).
pub struct Sampler(Id, bool, bool);

// SAFETY: MTLSamplerState is immutable and thread-safe per Apple's documentation.
unsafe impl Send for Sampler {}
// SAFETY: as above.
unsafe impl Sync for Sampler {}

impl Sampler {
    pub fn raw(&self) -> Id {
        self.0
    }

    /// Whether a nonzero `lod_bias` was applied (false where Metal has no `lodBias`).
    pub fn lod_bias_applied(&self) -> bool {
        self.1
    }

    /// Built with a compare function (for `sample_compare` on depth textures).
    pub fn is_comparison(&self) -> bool {
        self.2
    }

    /// The sampler's `MTLResourceID` (`-[MTLSamplerState gpuResourceID]`, macOS 13+): what a
    /// sampler field of an argument buffer or a heap record holds. Only valid for samplers
    /// built by [`Device::new_sampler_for_argument_buffers`].
    pub fn gpu_resource_id(&self) -> u64 {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> u64);
        // SAFETY: -[MTLSamplerState gpuResourceID] on a live sampler; MTLResourceID is one
        // u64 returned in x0.
        unsafe { f(self.0, sel!("gpuResourceID")) }
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        release(self.0);
    }
}

pub(crate) fn responds(obj: Id, s: Sel) -> bool {
    let f = msg!(unsafe extern "C" fn(Id, Sel, Sel) -> bool);
    // SAFETY: -[NSObject respondsToSelector:] on a live object.
    unsafe { f(obj, sel!("respondsToSelector:"), s) }
}

impl Device {
    /// How many distinct argument-buffer samplers this device allows
    /// (`maxArgumentBufferSamplerCount`; 1024, the documented minimum, where it is not there).
    pub fn max_argument_buffer_samplers(&self) -> usize {
        let s = sel!("maxArgumentBufferSamplerCount");
        if !responds(self.raw(), s) {
            return 1024;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: plain NSUInteger property getter; the device responds to it.
        unsafe { f(self.raw(), s) }
    }

    /// Build a sampler state. Err if a value is outside what Metal accepts.
    pub fn new_sampler(&self, d: &SamplerDesc) -> Result<Sampler, String> {
        self.sampler(d, false)
    }

    /// A sampler state shaders may read through argument buffers or heap records
    /// (`supportArgumentBuffers`; its [`Sampler::gpu_resource_id`] is valid). Metal caps such
    /// samplers per device (`maxArgumentBufferSamplerCount`, 1024 or more), so only samplers
    /// that go into a descriptor heap are built this way.
    pub fn new_sampler_for_argument_buffers(&self, d: &SamplerDesc) -> Result<Sampler, String> {
        self.sampler(d, true)
    }

    fn sampler(&self, d: &SamplerDesc, argument_buffers: bool) -> Result<Sampler, String> {
        if !(1..=16).contains(&d.max_anisotropy) {
            return Err(format!("max anisotropy {}", d.max_anisotropy));
        }
        let lods = [d.lod_min, d.lod_max, d.lod_bias];
        if lods.iter().any(|v| v.is_nan()) || d.lod_min < 0.0 || d.lod_max < d.lod_min {
            return Err(format!("LOD range {}..{}", d.lod_min, d.lod_max));
        }
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
        let set_f = msg!(unsafe extern "C" fn(Id, Sel, f32));
        let new_state = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
        let set_b = msg!(unsafe extern "C" fn(Id, Sel, bool));
        let mut bias = false;
        // SAFETY: `new` returns a +1 descriptor released below; every setter takes an
        // NSUInteger enum value or a float validated above; lodBias is only sent where the
        // descriptor responds to it; newSamplerStateWithDescriptor: returns +1 or nil.
        let s = unsafe {
            let desc = get(class!("MTLSamplerDescriptor"), sel!("new"));
            set(desc, sel!("setMinFilter:"), d.min as usize);
            set(desc, sel!("setMagFilter:"), d.mag as usize);
            set(desc, sel!("setMipFilter:"), d.mip as usize);
            set(desc, sel!("setSAddressMode:"), d.address[0] as usize);
            set(desc, sel!("setTAddressMode:"), d.address[1] as usize);
            set(desc, sel!("setRAddressMode:"), d.address[2] as usize);
            set(desc, sel!("setBorderColor:"), d.border as usize);
            set(desc, sel!("setMaxAnisotropy:"), d.max_anisotropy as usize);
            set_f(desc, sel!("setLodMinClamp:"), d.lod_min);
            set_f(desc, sel!("setLodMaxClamp:"), d.lod_max);
            if d.lod_bias != 0.0 && responds(desc, sel!("setLodBias:")) {
                set_f(desc, sel!("setLodBias:"), d.lod_bias);
                bias = true;
            }
            if let Some(f) = d.compare {
                set(desc, sel!("setCompareFunction:"), f as usize);
            }
            if argument_buffers {
                set_b(desc, sel!("setSupportArgumentBuffers:"), true);
            }
            let s = new_state(self.raw(), sel!("newSamplerStateWithDescriptor:"), desc);
            release(desc);
            s
        };
        if s.is_null() {
            return Err("newSamplerStateWithDescriptor failed".into());
        }
        Ok(Sampler(s, bias, d.compare.is_some()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ColorTarget, Load, PipelineDesc, PixelFormat, Pool, Primitive, RenderPass};
    use crate::{StorageMode, Texture, TextureUsage};

    fn plain() -> SamplerDesc {
        SamplerDesc::default()
    }

    /// The map key is the sampler's identity: a collision hands out the wrong sampler.
    #[test]
    fn key_tells_every_field_apart() {
        let base = plain();
        let variants = [
            SamplerDesc {
                min: Filter::Linear,
                ..base
            },
            SamplerDesc {
                mag: Filter::Linear,
                ..base
            },
            SamplerDesc {
                mip: MipFilter::Linear,
                ..base
            },
            SamplerDesc {
                address: [AddressMode::Repeat, base.address[1], base.address[2]],
                ..base
            },
            SamplerDesc {
                address: [base.address[0], AddressMode::Repeat, base.address[2]],
                ..base
            },
            SamplerDesc {
                address: [base.address[0], base.address[1], AddressMode::Repeat],
                ..base
            },
            SamplerDesc {
                border: BorderColor::OpaqueWhite,
                ..base
            },
            SamplerDesc {
                max_anisotropy: 4,
                ..base
            },
            SamplerDesc {
                lod_min: 1.0,
                ..base
            },
            SamplerDesc {
                lod_max: 1.0,
                ..base
            },
            SamplerDesc {
                lod_bias: 1.0,
                ..base
            },
            SamplerDesc {
                compare: Some(CompareFunction::Never),
                ..base
            },
            SamplerDesc {
                compare: Some(CompareFunction::Less),
                ..base
            },
        ];
        let mut keys: Vec<[u32; 12]> = variants.iter().map(SamplerDesc::key).collect();
        keys.push(base.key());
        let n = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), n);
        assert_eq!(base.key(), plain().key());
    }

    /// At the cap the closest sampler serves: a plain read must not get a comparison sampler
    /// while any plain one exists, and a wrong address mode loses to a wrong LOD.
    #[test]
    fn distance_orders_what_matters() {
        let want = SamplerDesc {
            min: Filter::Linear,
            ..plain()
        };
        let compare = SamplerDesc {
            compare: Some(CompareFunction::Less),
            ..want
        };
        let wrong_filter = SamplerDesc {
            min: Filter::Nearest,
            ..want
        };
        let wrong_address = SamplerDesc {
            address: [AddressMode::Repeat, want.address[1], want.address[2]],
            ..want
        };
        let wrong_lod = SamplerDesc {
            lod_bias: 2.0,
            ..want
        };
        assert_eq!(want.distance(&want), 0);
        assert!(want.distance(&wrong_lod) < want.distance(&wrong_filter));
        assert!(want.distance(&wrong_filter) < want.distance(&wrong_address));
        assert!(want.distance(&wrong_address) < want.distance(&compare));
    }

    /// Fullscreen triangle; the pixel shader returns tex.sample(s, cb[0].xy).
    const MSL: &str = "#include <metal_stdlib>
using namespace metal;
vertex float4 vs_main(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    return float4(p * 2 - 1, 0, 1);
}
fragment float4 ps_main(constant float4 *cb [[buffer(16)]], texture2d<float> t [[texture(0)]],
                        sampler s [[sampler(0)]]) {
    return t.sample(s, cb[0].xy);
}
";

    struct Rig {
        dev: Device,
        queue: crate::Queue,
        pipe: crate::RenderPipeline,
        tex: Texture,
        target: Texture,
    }

    /// A 2x1 texture: texel 0 = (0, 0, 0, 255), texel 1 = (200, 100, 40, 255).
    fn rig() -> Rig {
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let lib = dev.compile(MSL).unwrap();
        let (vs, ps) = (
            lib.function("vs_main").unwrap(),
            lib.function("ps_main").unwrap(),
        );
        let fmt = PixelFormat::Rgba8Unorm;
        let pipe = dev
            .new_render_pipeline(&PipelineDesc {
                vertex: &vs,
                fragment: Some(&ps),
                colors: &[Some(fmt)],
                depth: None,
                blend: &[],
                alpha_to_coverage: false,
                samples: 1,
                input_primitive: None,
                attributes: &[],
                layouts: &[],
            })
            .unwrap();
        let tex = dev
            .new_texture_2d(fmt, 2, 1, TextureUsage::SHADER_READ, StorageMode::Shared)
            .unwrap();
        tex.upload((0, 0, 2, 1), &[0, 0, 0, 255, 200, 100, 40, 255], 8)
            .unwrap();
        let target = dev
            .new_texture_2d(fmt, 1, 1, TextureUsage::RENDER_TARGET, StorageMode::Shared)
            .unwrap();
        Rig {
            dev,
            queue,
            pipe,
            tex,
            target,
        }
    }

    /// The colour `s` samples at (u, 0.5).
    fn sample(r: &Rig, s: &Sampler, u: f32) -> [u8; 4] {
        let mut cb = r.queue.command_buffer();
        let e = cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
            texture: &r.target,
            load: Load::DontCare,
            layers: crate::Layers::SINGLE,
        })]));
        e.set_pipeline(&r.pipe);
        let uv: Vec<u8> = [u, 0.5, 0.0, 0.0]
            .iter()
            .flat_map(|f: &f32| f.to_le_bytes())
            .collect();
        e.set_fragment_bytes(16, &uv);
        e.set_fragment_texture(0, &r.tex);
        e.set_fragment_sampler(0, s);
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
        cb.commit();
        cb.wait().unwrap();
        let mut p = [0u8; 4];
        r.target.read((0, 0, 1, 1), &mut p, 4).unwrap();
        p
    }

    const T0: [u8; 4] = [0, 0, 0, 255];
    const T1: [u8; 4] = [200, 100, 40, 255];

    #[test]
    fn filters_and_address_modes_give_exact_texels() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let r = rig();
        let mk = |d: SamplerDesc| r.dev.new_sampler(&d).unwrap();
        let point = mk(SamplerDesc::default());
        let linear = mk(SamplerDesc {
            min: Filter::Linear,
            mag: Filter::Linear,
            ..Default::default()
        });
        // u = 0.375: texel space 0.25 -> nearest texel 0; linear 0.75 * t0 + 0.25 * t1
        assert_eq!(sample(&r, &point, 0.375), T0);
        assert_eq!(sample(&r, &linear, 0.375), [50, 25, 10, 255]);
        assert_eq!(sample(&r, &point, 0.625), T1);

        let with = |a: AddressMode, border: BorderColor| {
            mk(SamplerDesc {
                address: [a; 3],
                border,
                ..Default::default()
            })
        };
        let b = BorderColor::TransparentBlack;
        let (clamp, wrap, mirror) = (
            with(AddressMode::ClampToEdge, b),
            with(AddressMode::Repeat, b),
            with(AddressMode::MirrorRepeat, b),
        );
        // u = 1.25: wrap -> 0.25 (texel 0), clamp -> texel 1, mirror -> 0.75 (texel 1)
        assert_eq!(sample(&r, &wrap, 1.25), T0);
        assert_eq!(sample(&r, &clamp, 1.25), T1);
        assert_eq!(sample(&r, &mirror, 1.25), T1);
        // u = 1.75: wrap -> 0.75 (texel 1), mirror -> 0.25 (texel 0)
        assert_eq!(sample(&r, &wrap, 1.75), T1);
        assert_eq!(sample(&r, &mirror, 1.75), T0);
        let zero = with(AddressMode::ClampToZero, b);
        assert_eq!(sample(&r, &zero, 1.75), [0, 0, 0, 0]);
        for (border, px) in [
            (BorderColor::TransparentBlack, [0, 0, 0, 0]),
            (BorderColor::OpaqueBlack, [0, 0, 0, 255]),
            (BorderColor::OpaqueWhite, [255, 255, 255, 255]),
        ] {
            let s = with(AddressMode::ClampToBorderColor, border);
            assert_eq!(sample(&r, &s, 1.75), px, "{border:?}");
            assert_eq!(sample(&r, &s, 0.625), T1, "{border:?} inside");
        }
    }

    #[test]
    fn sampler_descs_are_validated() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let ok = SamplerDesc {
            min: Filter::Linear,
            mag: Filter::Linear,
            mip: MipFilter::Linear,
            max_anisotropy: 16,
            lod_min: 1.0,
            lod_max: 4.0,
            lod_bias: -0.5,
            compare: Some(CompareFunction::LessEqual),
            ..Default::default()
        };
        dev.new_sampler(&ok).unwrap();
        for bad in [
            SamplerDesc {
                max_anisotropy: 0,
                ..ok
            },
            SamplerDesc {
                max_anisotropy: 17,
                ..ok
            },
            SamplerDesc {
                lod_min: -1.0,
                ..ok
            },
            SamplerDesc { lod_max: 0.5, ..ok },
            SamplerDesc {
                lod_bias: f32::NAN,
                ..ok
            },
        ] {
            assert!(dev.new_sampler(&bad).is_err(), "{bad:?}");
        }
    }
}
