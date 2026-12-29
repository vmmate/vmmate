//! Performance mode's frame generation (docs/designs/perfmode.md section 3): the generator
//! (block-matching motion on a luma pyramid and a motion-compensated blend, or MetalFX's
//! frame interpolator with the same motion and, with `VMMATE_PERFMODE_DEPTH=auto`, the game's
//! depth) and the process counters every performance-mode record carries. When an image is
//! generated and shown is the present stage's ([`crate::fgstage`], policy in
//! `vmmate_perfmode::fg`).
//!
//! Motion (current -> previous, full-resolution pixels, MetalFX's convention): luma at 1/4
//! and 1/16 of the size; one vector per 8x8 block of the 1/4 image (32x32 pixels), searched
//! +-4 at 1/16 (+-64 pixels), refined +-2 at 1/4 around that, zero and the four neighbours'
//! coarse vectors (3DRS-style candidates), then a 3x3 vector median. The block's mean
//! absolute luma difference is its confidence; their mean over the image detects a scene
//! cut (no image generated, the pacer resets).
//!
//! Generated image at phase t (0 previous, 1 current): mix(prev(x + t d), cur(x - (1 - t) d), t)
//! with d the vector at x, falling back to the nearer real image where the block did not
//! match (occlusion, HUD, transparency).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use vmmate_metal::{
    Buffer, ComputePipeline, Device, PixelFormat, Queue, RenderPipeline, StorageMode, Texture,
    TextureUsage,
};
pub(crate) use vmmate_upscale::profile::fg::Gen;

static UPSCALED: AtomicU64 = AtomicU64::new(0);
static GENERATED: AtomicU64 = AtomicU64::new(0);
static GEN_SKIPPED: AtomicU64 = AtomicU64::new(0);
/// Generated images shown by generator: MetalFX's, and those with the game's depth.
static GEN_FX: AtomicU64 = AtomicU64::new(0);
static GEN_DEPTH: AtomicU64 = AtomicU64::new(0);

/// Process totals: (presents scaled up into a larger image, generated images shown, generated
/// images not shown: a generation failure or timeout, or a show that failed).
pub fn perfmode_counters() -> (u64, u64, u64) {
    (
        UPSCALED.load(Ordering::Relaxed),
        GENERATED.load(Ordering::Relaxed),
        GEN_SKIPPED.load(Ordering::Relaxed),
    )
}

pub(crate) fn count_upscaled() {
    UPSCALED.fetch_add(1, Ordering::Relaxed);
}

/// Process totals of generated images shown: (by MetalFX, with the game's depth); the rest of
/// [`perfmode_counters`]' generated ones came from the flow.
pub fn generator_counters() -> (u64, u64) {
    (
        GEN_FX.load(Ordering::Relaxed),
        GEN_DEPTH.load(Ordering::Relaxed),
    )
}

pub(crate) fn count_gen_skipped() {
    GEN_SKIPPED.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn count_generated(how: Made) {
    GENERATED.fetch_add(1, Ordering::Relaxed);
    if how.by == Gen::MetalFx {
        GEN_FX.fetch_add(1, Ordering::Relaxed);
    }
    if how.depth {
        GEN_DEPTH.fetch_add(1, Ordering::Relaxed);
    }
}

/// A block whose mean absolute luma difference is above this did not match: the nearer real
/// image is shown there.
const BLOCK_MISS: f32 = 0.08;
/// A mean block difference above this is a scene cut.
const SCENE_CUT: f32 = 0.12;
/// Block size at 1/4 resolution.
const BLOCK: u32 = 8;

const MSL: &str = r#"#include <metal_stdlib>
using namespace metal;

static float luma(float3 c) { return dot(c, float3(0.299, 0.587, 0.114)); }

// one 1/4 texel: the mean of a 4x4 source block (four bilinear taps)
kernel void pm_luma4(texture2d<float, access::sample> src [[texture(0)]],
                     texture2d<float, access::write> dst [[texture(1)]],
                     uint2 g [[thread_position_in_grid]]) {
    if (g.x >= dst.get_width() || g.y >= dst.get_height()) return;
    constexpr sampler s(coord::pixel, filter::linear, address::clamp_to_edge);
    float2 b = float2(g) * 4.0;
    float a = luma(src.sample(s, b + float2(1.0, 1.0)).rgb) + luma(src.sample(s, b + float2(3.0, 1.0)).rgb)
            + luma(src.sample(s, b + float2(1.0, 3.0)).rgb) + luma(src.sample(s, b + float2(3.0, 3.0)).rgb);
    dst.write(float4(saturate(a * 0.25)), g);
}

// one 1/16 texel from the 1/4 luma
kernel void pm_down4(texture2d<float, access::sample> src [[texture(0)]],
                     texture2d<float, access::write> dst [[texture(1)]],
                     uint2 g [[thread_position_in_grid]]) {
    if (g.x >= dst.get_width() || g.y >= dst.get_height()) return;
    constexpr sampler s(coord::pixel, filter::linear, address::clamp_to_edge);
    float2 b = float2(g) * 4.0;
    float a = src.sample(s, b + float2(1.0, 1.0)).r + src.sample(s, b + float2(3.0, 1.0)).r
            + src.sample(s, b + float2(1.0, 3.0)).r + src.sample(s, b + float2(3.0, 3.0)).r;
    dst.write(float4(a * 0.25), g);
}

static float sad16(texture2d<float, access::read> p, texture2d<float, access::read> c, int2 o, int2 d) {
    int2 m = int2(p.get_width(), p.get_height()) - 1;
    float s = 0.0;
    for (int y = -1; y < 3; y++) for (int x = -1; x < 3; x++) {
        int2 q = o + int2(x, y);
        s += fabs(c.read(uint2(clamp(q, int2(0), m))).r - p.read(uint2(clamp(q + d, int2(0), m))).r);
    }
    return s;
}

// coarse search at 1/16: one vector per block (2x2 texels at 1/16), +-4, in 1/4 texels
kernel void pm_coarse(texture2d<float, access::read> p [[texture(0)]],
                      texture2d<float, access::read> c [[texture(1)]],
                      texture2d<float, access::write> mv [[texture(2)]],
                      uint2 g [[thread_position_in_grid]]) {
    if (g.x >= mv.get_width() || g.y >= mv.get_height()) return;
    int2 o = int2(g) * 2;
    float best = sad16(p, c, o, int2(0)) - 1e-3;
    int2 bd = int2(0);
    for (int dy = -4; dy <= 4; dy++) for (int dx = -4; dx <= 4; dx++) {
        float s = sad16(p, c, o, int2(dx, dy)) + 1e-4 * float(abs(dx) + abs(dy));
        if (s < best) { best = s; bd = int2(dx, dy); }
    }
    mv.write(float4(float2(bd * 4), 0.0, 0.0), g);
}

static float sad8(texture2d<float, access::read> p, texture2d<float, access::read> c, int2 o, int2 d) {
    int2 m = int2(p.get_width(), p.get_height()) - 1;
    float s = 0.0;
    for (int y = 0; y < 8; y++) for (int x = 0; x < 8; x++) {
        int2 q = o + int2(x, y);
        s += fabs(c.read(uint2(clamp(q, int2(0), m))).r - p.read(uint2(clamp(q + d, int2(0), m))).r);
    }
    return s * (1.0 / 64.0);
}

// refinement at 1/4: candidates zero, the block's and its neighbours' coarse vectors, +-2
// around the best; out: the vector in full-resolution pixels and the block's mean difference
kernel void pm_fine(texture2d<float, access::read> p [[texture(0)]],
                    texture2d<float, access::read> c [[texture(1)]],
                    texture2d<float, access::read> coarse [[texture(2)]],
                    texture2d<float, access::write> mv [[texture(3)]],
                    texture2d<float, access::write> err [[texture(4)]],
                    device atomic_uint* total [[buffer(0)]],
                    uint2 g [[thread_position_in_grid]]) {
    if (g.x >= mv.get_width() || g.y >= mv.get_height()) return;
    int2 o = int2(g) * 8;
    int2 cm = int2(coarse.get_width(), coarse.get_height()) - 1;
    int2 cand[6] = { int2(0), int2(coarse.read(g).xy),
        int2(coarse.read(uint2(clamp(int2(g) + int2(-1, 0), int2(0), cm))).xy),
        int2(coarse.read(uint2(clamp(int2(g) + int2(1, 0), int2(0), cm))).xy),
        int2(coarse.read(uint2(clamp(int2(g) + int2(0, -1), int2(0), cm))).xy),
        int2(coarse.read(uint2(clamp(int2(g) + int2(0, 1), int2(0), cm))).xy) };
    float best = 1e9;
    int2 bd = int2(0);
    for (int i = 0; i < 6; i++) {
        float s = sad8(p, c, o, cand[i]) + 1e-4 * float(abs(cand[i].x) + abs(cand[i].y));
        if (s < best) { best = s; bd = cand[i]; }
    }
    int2 center = bd;
    for (int dy = -2; dy <= 2; dy++) for (int dx = -2; dx <= 2; dx++) {
        int2 d = center + int2(dx, dy);
        float s = sad8(p, c, o, d) + 1e-4 * float(abs(d.x) + abs(d.y));
        if (s < best) { best = s; bd = d; }
    }
    mv.write(float4(float2(bd * 4), 0.0, 0.0), g);
    err.write(float4(best), g);
    atomic_fetch_add_explicit(total, uint(clamp(best, 0.0, 1.0) * 1000.0), memory_order_relaxed);
}

// 3x3 vector median (per component)
static float med9(thread float* v) {
    for (int i = 0; i < 5; i++) for (int j = i + 1; j < 9; j++) if (v[j] < v[i]) { float t = v[i]; v[i] = v[j]; v[j] = t; }
    return v[4];
}
kernel void pm_median(texture2d<float, access::read> src [[texture(0)]],
                      texture2d<float, access::write> dst [[texture(1)]],
                      uint2 g [[thread_position_in_grid]]) {
    if (g.x >= dst.get_width() || g.y >= dst.get_height()) return;
    int2 m = int2(src.get_width(), src.get_height()) - 1;
    float x[9], y[9];
    int n = 0;
    for (int j = -1; j <= 1; j++) for (int i = -1; i <= 1; i++) {
        float2 v = src.read(uint2(clamp(int2(g) + int2(i, j), int2(0), m))).xy;
        x[n] = v.x; y[n] = v.y; n++;
    }
    dst.write(float4(med9(x), med9(y), 0.0, 0.0), g);
}

// per-pixel motion for MetalFX's interpolator (RG16F at the image size)
kernel void pm_expand(texture2d<float, access::sample> mv [[texture(0)]],
                      texture2d<float, access::write> dst [[texture(1)]],
                      uint2 g [[thread_position_in_grid]]) {
    if (g.x >= dst.get_width() || g.y >= dst.get_height()) return;
    constexpr sampler s(coord::normalized, filter::linear, address::clamp_to_edge);
    float2 uv = (float2(g) + 0.5) / float2(dst.get_width(), dst.get_height());
    dst.write(float4(mv.sample(s, uv).xy, 0.0, 0.0), g);
}

struct V { float4 pos [[position]]; float2 uv; };
vertex V pm_vs(uint id [[vertex_id]]) {
    float2 p = float2((id << 1) & 2, id & 2);
    V v;
    v.pos = float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    v.uv = p;
    return v;
}
struct Blend { float t; float miss; float hud; float pad; };
fragment float4 pm_blend(V in [[stage_in]],
                         texture2d<float> prev [[texture(0)]],
                         texture2d<float> cur [[texture(1)]],
                         texture2d<float> mv [[texture(2)]],
                         texture2d<float> err [[texture(3)]],
                         constant Blend& b [[buffer(0)]]) {
    constexpr sampler lin(coord::normalized, filter::linear, address::clamp_to_edge);
    // B5: a pixel that did not change between the two images (a static HUD) is the newer one
    if (b.hud != 0.0) {
        uint2 px = uint2(in.pos.xy);
        float4 cp = cur.read(px);
        if (all(prev.read(px) == cp)) return cp;
    }
    float2 size = float2(cur.get_width(), cur.get_height());
    float2 d = mv.sample(lin, in.uv).xy / size;
    float e = err.sample(lin, in.uv).r;
    float4 a = prev.sample(lin, in.uv + b.t * d);
    float4 c = cur.sample(lin, in.uv - (1.0 - b.t) * d);
    float4 m = mix(a, c, b.t);
    float4 near = b.t < 0.5 ? prev.sample(lin, in.uv) : cur.sample(lin, in.uv);
    return mix(m, near, smoothstep(b.miss, 2.0 * b.miss, e));
}

// B5 after MetalFX: unchanged pixels get the newer image, the rest keep the generated one
fragment float4 pm_hud(V in [[stage_in]],
                       texture2d<float> prev [[texture(0)]],
                       texture2d<float> cur [[texture(1)]]) {
    uint2 px = uint2(in.pos.xy);
    float4 cp = cur.read(px);
    if (any(prev.read(px) != cp)) discard_fragment();
    return cp;
}

// B4: the game's depth (any depth format, sampled as depth) into MetalFX's R32Float input
fragment float pm_depth(V in [[stage_in]], depth2d<float> d [[texture(0)]]) {
    return d.read(uint2(in.pos.xy));
}
"#;

struct Kernels {
    luma4: ComputePipeline,
    down4: ComputePipeline,
    coarse: ComputePipeline,
    fine: ComputePipeline,
    median: ComputePipeline,
    expand: ComputePipeline,
    lib: vmmate_metal::Library,
}

/// How an image was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Made {
    pub(crate) by: Gen,
    /// MetalFX had the game's depth (B4).
    pub(crate) depth: bool,
}

/// What [`Interpolator::generate`] is asked for besides the two images.
#[derive(Clone, Copy, Default)]
pub(crate) struct Opts<'a> {
    /// MetalFX's interpolator (B3: [`vmmate_perfmode::fg::choose`]); else the flow.
    pub(crate) metalfx: bool,
    /// The newer image's depth and whether it is reversed (B4): MetalFX's depth input.
    pub(crate) depth: Option<(&'a Texture, bool)>,
    /// Unchanged pixels show the newer image (B5).
    pub(crate) hud: bool,
}

/// Per-size working textures.
struct Work {
    key: (u32, u32, PixelFormat),
    luma4: [Texture; 2],
    luma16: [Texture; 2],
    coarse: Texture,
    fine: Texture,
    median: Texture,
    err: Texture,
    mid: Arc<Texture>,
    total: Buffer,
    /// MetalFX's interpolator for this size (opt-in) and its inputs.
    fx: Option<(vmmate_metal::FrameInterpolator, Texture, Texture)>,
    /// MetalFX's depth input holds the flat far plane (not a game's depth).
    flat: bool,
}

/// Why [`Interpolator::generate`] made nothing.
#[derive(Debug)]
pub(crate) enum GenError {
    /// Done, but later than the bound (its inputs are no longer read).
    Late,
    /// Not done even after [`DRAIN`]: the GPU may still read its inputs.
    Hung,
    Failed(String),
}

impl std::fmt::Display for GenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GenError::Late => f.write_str("late"),
            GenError::Hung => f.write_str("not completed in 2 s"),
            GenError::Failed(e) => f.write_str(e),
        }
    }
}

/// How long a late generation is waited for before its inputs are given back.
const DRAIN: Duration = Duration::from_secs(2);

/// What [`Interpolator::generate`] made.
pub(crate) enum Generated {
    Image(Arc<Texture>, Made),
    /// The two images do not belong together: nothing to show, the pacer resets.
    SceneCut,
}

/// The generator of one feed (its own queue: the feed thread waits for it, bounded).
pub(crate) struct Interpolator {
    device: Device,
    queue: Queue,
    kernels: Option<Kernels>,
    blend: std::collections::HashMap<PixelFormat, RenderPipeline>,
    hud: std::collections::HashMap<PixelFormat, RenderPipeline>,
    depth: Option<RenderPipeline>,
    work: Option<Work>,
    fx_failed: bool,
    /// MetalFX's interpolator exists on this GPU and system (asked once).
    fx_caps: Option<bool>,
}

fn private(
    dev: &Device,
    f: PixelFormat,
    (w, h): (u32, u32),
    usage: TextureUsage,
) -> Result<Texture, String> {
    dev.new_texture_2d(f, w.max(1), h.max(1), usage, StorageMode::Private)
}

fn groups((w, h): (u32, u32)) -> (u32, u32, u32) {
    (w.div_ceil(8), h.div_ceil(8), 1)
}

impl Interpolator {
    pub(crate) fn new(device: &Device) -> Result<Interpolator, String> {
        Ok(Interpolator {
            device: device.clone(),
            queue: device.new_queue()?,
            kernels: None,
            blend: std::collections::HashMap::new(),
            hud: std::collections::HashMap::new(),
            depth: None,
            work: None,
            fx_failed: false,
            fx_caps: None,
        })
    }

    /// Whether MetalFX's interpolator can make images here (B3): supported on this GPU and
    /// system (`+supportsDevice:`, M1 baseline: asked at run time) and not failed before.
    pub(crate) fn fx_ok(&mut self) -> bool {
        let d = &self.device;
        !self.fx_failed
            && *self
                .fx_caps
                .get_or_insert_with(|| d.metalfx_caps().frame_interpolation)
    }

    fn kernels(&mut self) -> Result<&Kernels, String> {
        if self.kernels.is_none() {
            let lib = self.device.compile(MSL)?;
            let k = |n: &str| -> Result<ComputePipeline, String> {
                self.device.new_compute_pipeline(&lib.function(n)?)
            };
            self.kernels = Some(Kernels {
                luma4: k("pm_luma4")?,
                down4: k("pm_down4")?,
                coarse: k("pm_coarse")?,
                fine: k("pm_fine")?,
                median: k("pm_median")?,
                expand: k("pm_expand")?,
                lib,
            });
        }
        self.kernels
            .as_ref()
            .ok_or_else(|| "interpolation kernels".into())
    }

    /// A full-screen pipeline of fragment function `fs` into `format`.
    fn pipeline(&mut self, fs: &str, format: PixelFormat) -> Result<RenderPipeline, String> {
        let lib = &self.kernels()?.lib;
        let (vs, fs) = (lib.function("pm_vs")?, lib.function(fs)?);
        self.device
            .new_render_pipeline(&vmmate_metal::PipelineDesc {
                vertex: &vs,
                fragment: Some(&fs),
                colors: &[Some(format)],
                depth: None,
                blend: &[],
                alpha_to_coverage: false,
                samples: 1,
                input_primitive: None,
                attributes: &[],
                layouts: &[],
            })
    }

    fn blend_pipeline(&mut self, format: PixelFormat) -> Result<(), String> {
        if !self.blend.contains_key(&format) {
            let p = self.pipeline("pm_blend", format)?;
            self.blend.insert(format, p);
        }
        Ok(())
    }

    fn work(&mut self, cur: &Texture, metalfx: bool) -> Result<(), String> {
        let key = (cur.width(), cur.height(), cur.format());
        let want_fx = metalfx && !self.fx_failed;
        if self
            .work
            .as_ref()
            .is_some_and(|w| w.key == key && (w.fx.is_some() || !want_fx))
        {
            return Ok(());
        }
        let d = &self.device;
        let rw = TextureUsage::SHADER_READ | TextureUsage::SHADER_WRITE;
        let q = (key.0.div_ceil(4), key.1.div_ceil(4));
        let s = (q.0.div_ceil(4), q.1.div_ceil(4));
        let blocks = (q.0.div_ceil(BLOCK), q.1.div_ceil(BLOCK));
        let l = |size| private(d, PixelFormat::R16Float, size, rw);
        let v = |size| private(d, PixelFormat::Rg16Float, size, rw);
        let mut fx = None;
        if metalfx && !self.fx_failed {
            match vmmate_metal::FrameInterpolator::new(
                d,
                &vmmate_metal::FrameInterpolatorDesc {
                    color: key.2,
                    output: key.2,
                    depth: PixelFormat::R32Float,
                    motion: PixelFormat::Rg16Float,
                    size: (key.0, key.1),
                },
            ) {
                Ok(f) => {
                    let depth_usage = f.depth_usage() | rw | TextureUsage::RENDER_TARGET;
                    let depth = private(d, PixelFormat::R32Float, (key.0, key.1), depth_usage)?;
                    let motion = private(
                        d,
                        PixelFormat::Rg16Float,
                        (key.0, key.1),
                        f.motion_usage() | rw,
                    )?;
                    // no game depth is known: a flat far plane, written once
                    let mut cb = self.queue.command_buffer();
                    let colors = [Some(vmmate_metal::ColorTarget {
                        texture: &depth,
                        load: vmmate_metal::Load::Clear([1.0, 0.0, 0.0, 0.0]),
                        layers: vmmate_metal::Layers::SINGLE,
                    })];
                    let _ = cb.render_pass(&vmmate_metal::RenderPass::colors(&colors));
                    cb.commit();
                    match cb.wait_for(DRAIN) {
                        Some(Ok(())) => fx = Some((f, depth, motion)),
                        _ => {
                            self.fx_failed = true;
                            eprintln!("vmmate-gpu: perfmode: MetalFX depth clear failed: flow");
                        }
                    }
                }
                Err(e) => {
                    self.fx_failed = true;
                    eprintln!(
                        "vmmate-gpu: perfmode: MetalFX frame interpolation refused ({e}): flow"
                    );
                }
            }
        }
        let mid_usage = TextureUsage::SHADER_READ
            | TextureUsage::RENDER_TARGET
            | fx.as_ref()
                .map_or(TextureUsage(0), |(f, _, _)| f.output_usage());
        self.work = Some(Work {
            key,
            luma4: [l(q)?, l(q)?],
            luma16: [l(s)?, l(s)?],
            coarse: v(blocks)?,
            fine: v(blocks)?,
            median: v(blocks)?,
            err: l(blocks)?,
            mid: Arc::new(private(d, key.2, (key.0, key.1), mid_usage)?),
            total: d.new_buffer(4)?,
            fx,
            flat: true,
        });
        Ok(())
    }

    /// Builds what generating images of `cur`'s size and format needs (kernels, work
    /// textures, MetalFX's interpolator when `metalfx`, the pipelines). An error here repeats
    /// for every image of that kind.
    pub(crate) fn prepare(&mut self, cur: &Texture, metalfx: bool) -> Result<(), String> {
        self.kernels()?;
        self.work(cur, metalfx)?;
        self.blend_pipeline(cur.format())?;
        if !self.hud.contains_key(&cur.format()) {
            let p = self.pipeline("pm_hud", cur.format())?;
            self.hud.insert(cur.format(), p);
        }
        if self.depth.is_none() {
            self.depth = Some(self.pipeline("pm_depth", PixelFormat::R32Float)?);
        }
        Ok(())
    }

    /// The image at phase `t` between `prev` and `cur` (same size and format; private
    /// textures the feed keeps alive until this returns). Waits for the GPU (bounded by
    /// `timeout`). `delta` is the time between the two real images (MetalFX's input).
    pub(crate) fn generate(
        &mut self,
        prev: &Texture,
        cur: &Texture,
        t: f32,
        delta: Duration,
        timeout: Duration,
        opts: &Opts<'_>,
    ) -> Result<Generated, GenError> {
        if (prev.width(), prev.height(), prev.format()) != (cur.width(), cur.height(), cur.format())
        {
            return Err(GenError::Failed("interpolation inputs differ".into()));
        }
        self.prepare(cur, opts.metalfx).map_err(GenError::Failed)?;
        let (Some(k), Some(w), Some(blend), Some(hud), Some(depth_pipe)) = (
            self.kernels.as_ref(),
            self.work.as_mut(),
            self.blend.get(&cur.format()),
            self.hud.get(&cur.format()),
            self.depth.as_ref(),
        ) else {
            return Err(GenError::Failed("interpolation state".into()));
        };
        let _pool = vmmate_metal::Pool::new();
        w.total.write(0, &[0u8; 4]).map_err(GenError::Failed)?;
        let fx = w
            .fx
            .as_mut()
            .filter(|_| opts.metalfx && (t - 0.5).abs() <= vmmate_upscale::profile::fg::FX_PHASE);
        let mut cb = self.queue.command_buffer();
        {
            let e = cb.compute();
            for (i, src) in [prev, cur].into_iter().enumerate() {
                let q = (w.luma4[i].width(), w.luma4[i].height());
                e.set_pipeline(&k.luma4);
                e.set_texture(0, src);
                e.set_texture(1, &w.luma4[i]);
                e.dispatch(groups(q), (8, 8, 1));
                let s = (w.luma16[i].width(), w.luma16[i].height());
                e.set_pipeline(&k.down4);
                e.set_texture(0, &w.luma4[i]);
                e.set_texture(1, &w.luma16[i]);
                e.dispatch(groups(s), (8, 8, 1));
            }
            let blocks = (w.coarse.width(), w.coarse.height());
            e.set_pipeline(&k.coarse);
            e.set_texture(0, &w.luma16[0]);
            e.set_texture(1, &w.luma16[1]);
            e.set_texture(2, &w.coarse);
            e.dispatch(groups(blocks), (8, 8, 1));
            e.set_pipeline(&k.fine);
            e.set_texture(0, &w.luma4[0]);
            e.set_texture(1, &w.luma4[1]);
            e.set_texture(2, &w.coarse);
            e.set_texture(3, &w.fine);
            e.set_texture(4, &w.err);
            e.set_buffer(0, &w.total, 0).map_err(GenError::Failed)?;
            e.dispatch(groups(blocks), (8, 8, 1));
            e.set_pipeline(&k.median);
            e.set_texture(0, &w.fine);
            e.set_texture(1, &w.median);
            e.dispatch(groups(blocks), (8, 8, 1));
            if let Some((_, _, motion)) = &fx {
                e.set_pipeline(&k.expand);
                e.set_texture(0, &w.median);
                e.set_texture(1, motion);
                e.dispatch(groups((motion.width(), motion.height())), (8, 8, 1));
            }
        }
        let mut made = Made {
            by: Gen::Flow,
            depth: false,
        };
        if let Some((fx, depth, motion)) = fx {
            // B4: the game's depth when it fits the image, else the flat far plane
            let game = opts.depth.filter(|(d, _)| {
                (d.width(), d.height()) == (cur.width(), cur.height()) && d.samples() == 1
            });
            if game.is_some() || !w.flat {
                let colors = [Some(vmmate_metal::ColorTarget {
                    texture: depth,
                    load: match game {
                        Some(_) => vmmate_metal::Load::DontCare,
                        None => vmmate_metal::Load::Clear([1.0, 0.0, 0.0, 0.0]),
                    },
                    layers: vmmate_metal::Layers::SINGLE,
                })];
                let enc = cb.render_pass(&vmmate_metal::RenderPass::colors(&colors));
                if let Some((d, _)) = game {
                    enc.set_pipeline(depth_pipe);
                    enc.set_fragment_texture(0, d);
                    enc.draw(vmmate_metal::Primitive::Triangle, 0, 3, 1, 0);
                }
                w.flat = game.is_none();
            }
            if fx
                .encode(
                    &mut cb,
                    &vmmate_metal::InterpolatorFrame {
                        color: cur,
                        prev,
                        depth,
                        motion,
                        output: &w.mid,
                        delta_time: delta.as_secs_f32(),
                        reset: false,
                        depth_reversed: game.is_some_and(|(_, r)| r),
                    },
                )
                .is_ok()
            {
                made = Made {
                    by: Gen::MetalFx,
                    depth: game.is_some(),
                };
                if opts.hud {
                    let colors = [Some(vmmate_metal::ColorTarget {
                        texture: &w.mid,
                        load: vmmate_metal::Load::Load,
                        layers: vmmate_metal::Layers::SINGLE,
                    })];
                    let enc = cb.render_pass(&vmmate_metal::RenderPass::colors(&colors));
                    enc.set_pipeline(hud);
                    enc.set_fragment_texture(0, prev);
                    enc.set_fragment_texture(1, cur);
                    enc.draw(vmmate_metal::Primitive::Triangle, 0, 3, 1, 0);
                }
            }
        }
        if made.by == Gen::Flow {
            let colors = [Some(vmmate_metal::ColorTarget {
                texture: &w.mid,
                load: vmmate_metal::Load::DontCare,
                layers: vmmate_metal::Layers::SINGLE,
            })];
            let enc = cb.render_pass(&vmmate_metal::RenderPass::colors(&colors));
            enc.set_pipeline(blend);
            enc.set_fragment_texture(0, prev);
            enc.set_fragment_texture(1, cur);
            enc.set_fragment_texture(2, &w.median);
            enc.set_fragment_texture(3, &w.err);
            let mut b = [0u8; 16];
            b[0..4].copy_from_slice(&t.clamp(0.0, 1.0).to_le_bytes());
            b[4..8].copy_from_slice(&BLOCK_MISS.to_le_bytes());
            b[8..12].copy_from_slice(&f32::from(u8::from(opts.hud)).to_le_bytes());
            enc.set_fragment_bytes(0, &b);
            enc.draw(vmmate_metal::Primitive::Triangle, 0, 3, 1, 0);
        }
        cb.commit();
        match cb.wait_for(timeout) {
            Some(Ok(())) => {}
            Some(Err(e)) => return Err(GenError::Failed(e)),
            // its inputs (the feed's slots) stay read until it is done
            None => {
                return Err(match cb.wait_for(DRAIN) {
                    Some(_) => GenError::Late,
                    None => GenError::Hung,
                });
            }
        }
        let mut total = [0u8; 4];
        w.total.read(0, &mut total).map_err(GenError::Failed)?;
        let blocks = f64::from(w.err.width() * w.err.height()).max(1.0);
        let mean = f64::from(u32::from_le_bytes(total)) / 1000.0 / blocks;
        if mean > f64::from(SCENE_CUT) {
            return Ok(Generated::SceneCut);
        }
        Ok(Generated::Image(w.mid.clone(), made))
    }
}

#[cfg(test)]
#[path = "interp_tests.rs"]
mod tests;
