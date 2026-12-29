// metal4-encode-bench: CPU cost of encoding draws, classic Metal vs Metal 4 (2026-11-02).
// See docs/designs/metal4-encoding.md section 4 for the method and results.
//
// Build:  clang -O2 -fobjc-arc -framework Metal -framework Foundation scripts/metal4-encode-bench.m -o <out>
// Run:    <out> [--draws N] [--passes P] [--binds M] [--frames F] [--threads T] [--variant V]
//   MTL_DEBUG_LAYER=1 in the environment validates every call (slow; for correctness, not timing).
//   N draws per frame split over P render passes (one encoder each), M bind changes per draw (half buffer
//   addresses, half textures, every draw a different object than the draw before), 16 bytes of per-draw
//   constants read by both stages. T > 1 splits the passes over T threads, one command buffer each.
//   Variants (default: all, interleaved per round):
//     classic      MTLCommandQueue, retained command buffers, setVertexBytes/setFragmentBytes + M
//                  setFragmentBuffer/setFragmentTexture + draw (what vmmate-gpu does today).
//     classic-unr  same with commandBufferWithUnretainedReferences (resources resident via a residency set).
//     classic-ab   argument-buffer ring: each draw writes one 256-byte record (constants, 8 buffer
//                  addresses, 8 texture ids) and sets one buffer offset per stage; residency set.
//     classic-tr   texture records (vmmate-gpu VMMATE_GPU_RECORDS=1): as classic, but the textures go into one
//                  record of 8 resource ids (setFragmentBytes, rebuilt only when a texture changed), each
//                  texture declared with useResources once per encoder; retained command buffers.
//     mtl4         MTL4CommandQueue + per-frame MTL4CommandAllocator, one MTL4ArgumentTable; per draw the
//                  constants go to a ring (setAddress) and the M changes are setAddress/setTexture.
//     mtl4-ab      Metal 4 with the argument-buffer ring: one setAddress per draw (the sota §2.4 design).
// Prints per variant: encode CPU µs per draw (thread CPU time of the encoding threads, from the first
// encoder call to commit), wall µs per frame, and µs per pass (encoder create + end) from a P-pass run.
// Exit 0 when every frame completed on the GPU; 2 when Metal 4 is unavailable (macOS < 26).
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define FLIGHT 3
#define POOL 16
#define REC 256

static int g_draws = 2000, g_passes = 1, g_binds = 8, g_frames = 60, g_threads = 1;

static const char *kSrc =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "struct V { float4 p [[position]]; };\n"
    "vertex V vs(uint vid [[vertex_id]], constant float4 *c [[buffer(0)]]) {\n"
    "  float2 q = float2((vid & 1) ? 0.02 : -0.02, (vid & 2) ? 0.02 : -0.02) + c[0].xy;\n"
    "  V o; o.p = float4(q, 0, 1); return o; }\n"
    "fragment float4 fs(V i [[stage_in]], constant float4 *c [[buffer(0)]],\n"
    "  device const float4 *b1 [[buffer(1)]], device const float4 *b2 [[buffer(2)]],\n"
    "  device const float4 *b3 [[buffer(3)]], device const float4 *b4 [[buffer(4)]],\n"
    "  device const float4 *b5 [[buffer(5)]], device const float4 *b6 [[buffer(6)]],\n"
    "  device const float4 *b7 [[buffer(7)]], device const float4 *b8 [[buffer(8)]],\n"
    "  texture2d<float> t0 [[texture(0)]], texture2d<float> t1 [[texture(1)]],\n"
    "  texture2d<float> t2 [[texture(2)]], texture2d<float> t3 [[texture(3)]],\n"
    "  texture2d<float> t4 [[texture(4)]], texture2d<float> t5 [[texture(5)]],\n"
    "  texture2d<float> t6 [[texture(6)]], texture2d<float> t7 [[texture(7)]]) {\n"
    "  uint2 z = uint2(0);\n"
    "  float4 s = c[0] + b1[0] + b2[0] + b3[0] + b4[0] + b5[0] + b6[0] + b7[0] + b8[0];\n"
    "  s += t0.read(z) + t1.read(z) + t2.read(z) + t3.read(z) + t4.read(z) + t5.read(z) + t6.read(z) + t7.read(z);\n"
    "  return s * 0.001; }\n"
    // Argument-buffer (bindless) variant: one record per draw.
    "struct A { float4 c; device const float4 *b[8]; texture2d<float> t[8]; };\n"
    "vertex V vs_ab(uint vid [[vertex_id]], constant A &a [[buffer(0)]]) {\n"
    "  float2 q = float2((vid & 1) ? 0.02 : -0.02, (vid & 2) ? 0.02 : -0.02) + a.c.xy;\n"
    "  V o; o.p = float4(q, 0, 1); return o; }\n"
    "fragment float4 fs_ab(V i [[stage_in]], constant A &a [[buffer(0)]]) {\n"
    "  float4 s = a.c; uint2 z = uint2(0);\n"
    "  for (int k = 0; k < 8; k++) { s += a.b[k][0]; s += a.t[k].read(z); }\n"
    "  return s * 0.001; }\n"
    // Texture-record variant (vmmate-gpu VMMATE_GPU_RECORDS): buffers bound per slot, textures in one
    // record of resource ids sent with setFragmentBytes.
    "struct TR { texture2d<float> t[8]; };\n"
    "fragment float4 fs_tr(V i [[stage_in]], constant float4 *c [[buffer(0)]],\n"
    "  device const float4 *b1 [[buffer(1)]], device const float4 *b2 [[buffer(2)]],\n"
    "  device const float4 *b3 [[buffer(3)]], device const float4 *b4 [[buffer(4)]],\n"
    "  device const float4 *b5 [[buffer(5)]], device const float4 *b6 [[buffer(6)]],\n"
    "  device const float4 *b7 [[buffer(7)]], device const float4 *b8 [[buffer(8)]],\n"
    "  constant TR &tr [[buffer(29)]]) {\n"
    "  uint2 z = uint2(0);\n"
    "  float4 s = c[0] + b1[0] + b2[0] + b3[0] + b4[0] + b5[0] + b6[0] + b7[0] + b8[0];\n"
    "  for (int k = 0; k < 8; k++) s += tr.t[k].read(z);\n"
    "  return s * 0.001; }\n";

// The CPU layout of A (Apple-silicon argument buffers tier 2: plain pointers and 8-byte resource ids).
typedef struct {
    float c[4];
    uint64_t b[8];
    uint64_t t[8];
} Rec;

enum { V_CLASSIC, V_CLASSIC_UNR, V_CLASSIC_AB, V_CLASSIC_TR, V_MTL4, V_MTL4_AB, V_COUNT };
static const char *kNames[V_COUNT] = {"classic", "classic-unr", "classic-ab", "classic-tr", "mtl4", "mtl4-ab"};

static uint64_t now_ns(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW); }
static uint64_t thread_ns(void) { return clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID); }

typedef struct {
    id<MTLDevice> dev;
    id<MTLRenderPipelineState> pso, pso_ab, pso_tr;
    id<MTLBuffer> bufs[POOL];
    id<MTLTexture> texs[POOL];
    id<MTLTexture> rt;
    id<MTLBuffer> ring[FLIGHT]; // per-frame constants / records, REC bytes per draw
    id<MTLResidencySet> rs;
    id<MTLSharedEvent> ev;
    uint64_t serial;
    // classic
    id<MTLCommandQueue> q;
    // Metal 4
    id<MTL4CommandQueue> q4;
    id<MTL4CommandAllocator> alloc[FLIGHT][16];
    id<MTL4CommandBuffer> cb4[16];
    id<MTL4ArgumentTable> table[16];
} Ctx;

typedef struct {
    Ctx *c;
    int variant, frame, tidx, pass0, pass1, draw0;
    id<MTLCommandBuffer> cb; // classic: created in order by the caller
    uint64_t cpu_ns;
} Job;

static MTLRenderPassDescriptor *classic_pass(Ctx *c, int first) {
    MTLRenderPassDescriptor *d = [MTLRenderPassDescriptor renderPassDescriptor];
    d.colorAttachments[0].texture = c->rt;
    d.colorAttachments[0].loadAction = first ? MTLLoadActionClear : MTLLoadActionLoad;
    d.colorAttachments[0].storeAction = MTLStoreActionStore;
    return d;
}

static MTL4RenderPassDescriptor *mtl4_pass(Ctx *c, int first) {
    MTL4RenderPassDescriptor *d = [[MTL4RenderPassDescriptor alloc] init];
    d.colorAttachments[0].texture = c->rt;
    d.colorAttachments[0].loadAction = first ? MTLLoadActionClear : MTLLoadActionLoad;
    d.colorAttachments[0].storeAction = MTLStoreActionStore;
    return d;
}

static inline void fill_rec(Ctx *c, Rec *r, int d) {
    r->c[0] = (float)(d % 50) * 0.02f - 0.5f;
    r->c[1] = (float)(d / 50 % 50) * 0.02f - 0.5f;
    r->c[2] = r->c[3] = 0;
    for (int k = 0; k < 8; k++) {
        r->b[k] = c->bufs[(d + k) % POOL].gpuAddress;
        r->t[k] = c->texs[(d + k) % POOL].gpuResourceID._impl;
    }
}

// Encodes passes [pass0, pass1) of one frame. Draws are numbered globally (draw0 = first draw of pass0).
static void encode(Job *j) {
    Ctx *c = j->c;
    const int per_pass = g_draws / g_passes;
    const int nb = (g_binds + 1) / 2, nt = g_binds / 2; // buffer and texture changes per draw
    uint8_t *ring = (uint8_t *)c->ring[j->frame % FLIGHT].contents;
    uint64_t ring_va = c->ring[j->frame % FLIGHT].gpuAddress;
    MTLViewport vp = {0, 0, 256, 256, 0, 1};
    uint64_t t0 = thread_ns();
    int d = j->draw0;
    if (j->variant < V_MTL4) {
        id<MTLCommandBuffer> cb = j->cb;
        for (int p = j->pass0; p < j->pass1; p++) {
            id<MTLRenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:classic_pass(c, p == 0)];
            [e setViewport:vp];
            if (j->variant == V_CLASSIC_AB) {
                [e setRenderPipelineState:c->pso_ab];
                [e setVertexBuffer:c->ring[j->frame % FLIGHT] offset:0 atIndex:0];
                [e setFragmentBuffer:c->ring[j->frame % FLIGHT] offset:0 atIndex:0];
                for (int i = 0; i < per_pass; i++, d++) {
                    fill_rec(c, (Rec *)(ring + (size_t)d * REC), d);
                    [e setVertexBufferOffset:(NSUInteger)d * REC atIndex:0];
                    [e setFragmentBufferOffset:(NSUInteger)d * REC atIndex:0];
                    [e drawPrimitives:MTLPrimitiveTypeTriangleStrip vertexStart:0 vertexCount:4];
                }
            } else if (j->variant == V_CLASSIC_TR) {
                // what vmmate-gpu's texture records do: the record is rebuilt only when a texture slot
                // changed, and each texture is declared (useResources) once per encoder
                [e setRenderPipelineState:c->pso_tr];
                int cur[8];
                uint32_t declared = 0;
                for (int k = 0; k < 8; k++) {
                    [e setFragmentBuffer:c->bufs[k] offset:0 atIndex:1 + k];
                    cur[k] = k;
                }
                int first = 1;
                for (int i = 0; i < per_pass; i++, d++) {
                    float k4[4] = {(float)(d % 50) * 0.02f - 0.5f, (float)(d / 50 % 50) * 0.02f - 0.5f, 0, 0};
                    [e setVertexBytes:k4 length:16 atIndex:0];
                    [e setFragmentBytes:k4 length:16 atIndex:0];
                    for (int k = 0; k < nb; k++) [e setFragmentBuffer:c->bufs[(d + k) % POOL] offset:0 atIndex:1 + k];
                    for (int k = 0; k < nt; k++) cur[k] = (d + k) % POOL;
                    if (nt > 0 || first) {
                        uint64_t rec[8];
                        id<MTLResource> use[8];
                        int nu = 0;
                        for (int k = 0; k < 8; k++) {
                            rec[k] = c->texs[cur[k]].gpuResourceID._impl;
                            if (!(declared & (1u << cur[k]))) {
                                declared |= 1u << cur[k];
                                use[nu++] = c->texs[cur[k]];
                            }
                        }
                        if (nu) [e useResources:use count:(NSUInteger)nu usage:MTLResourceUsageRead stages:MTLRenderStageFragment];
                        [e setFragmentBytes:rec length:sizeof rec atIndex:29];
                        first = 0;
                    }
                    [e drawPrimitives:MTLPrimitiveTypeTriangleStrip vertexStart:0 vertexCount:4];
                }
            } else {
                [e setRenderPipelineState:c->pso];
                for (int k = 0; k < 8; k++) {
                    [e setFragmentBuffer:c->bufs[k] offset:0 atIndex:1 + k];
                    [e setFragmentTexture:c->texs[k] atIndex:k];
                }
                for (int i = 0; i < per_pass; i++, d++) {
                    float k4[4] = {(float)(d % 50) * 0.02f - 0.5f, (float)(d / 50 % 50) * 0.02f - 0.5f, 0, 0};
                    [e setVertexBytes:k4 length:16 atIndex:0];
                    [e setFragmentBytes:k4 length:16 atIndex:0];
                    for (int k = 0; k < nb; k++) [e setFragmentBuffer:c->bufs[(d + k) % POOL] offset:0 atIndex:1 + k];
                    for (int k = 0; k < nt; k++) [e setFragmentTexture:c->texs[(d + k) % POOL] atIndex:k];
                    [e drawPrimitives:MTLPrimitiveTypeTriangleStrip vertexStart:0 vertexCount:4];
                }
            }
            [e endEncoding];
        }
    } else {
        int slot = j->tidx;
        id<MTL4CommandBuffer> cb = c->cb4[slot];
        id<MTL4CommandAllocator> al = c->alloc[j->frame % FLIGHT][slot];
        id<MTL4ArgumentTable> tb = c->table[slot];
        [al reset]; // the GPU finished this frame slot's previous use (frame() waited)
        [cb beginCommandBufferWithAllocator:al];
        for (int p = j->pass0; p < j->pass1; p++) {
            id<MTL4RenderCommandEncoder> e = [cb renderCommandEncoderWithDescriptor:mtl4_pass(c, p == 0)];
            [e setViewport:vp];
            [e setArgumentTable:tb atStages:MTLRenderStageVertex | MTLRenderStageFragment];
            if (j->variant == V_MTL4_AB) {
                [e setRenderPipelineState:c->pso_ab];
                for (int i = 0; i < per_pass; i++, d++) {
                    fill_rec(c, (Rec *)(ring + (size_t)d * REC), d);
                    [tb setAddress:ring_va + (uint64_t)d * REC atIndex:0];
                    [e drawPrimitives:MTLPrimitiveTypeTriangleStrip vertexStart:0 vertexCount:4];
                }
            } else {
                [e setRenderPipelineState:c->pso];
                for (int k = 0; k < 8; k++) {
                    [tb setAddress:c->bufs[k].gpuAddress atIndex:1 + k];
                    [tb setTexture:c->texs[k].gpuResourceID atIndex:k];
                }
                for (int i = 0; i < per_pass; i++, d++) {
                    float *k4 = (float *)(ring + (size_t)d * REC);
                    k4[0] = (float)(d % 50) * 0.02f - 0.5f;
                    k4[1] = (float)(d / 50 % 50) * 0.02f - 0.5f;
                    k4[2] = k4[3] = 0;
                    [tb setAddress:ring_va + (uint64_t)d * REC atIndex:0];
                    for (int k = 0; k < nb; k++) [tb setAddress:c->bufs[(d + k) % POOL].gpuAddress atIndex:1 + k];
                    for (int k = 0; k < nt; k++) [tb setTexture:c->texs[(d + k) % POOL].gpuResourceID atIndex:k];
                    [e drawPrimitives:MTLPrimitiveTypeTriangleStrip vertexStart:0 vertexCount:4];
                }
            }
            [e endEncoding];
        }
        [cb endCommandBuffer];
    }
    j->cpu_ns = thread_ns() - t0;
}

static void *encode_thread(void *a) {
    @autoreleasepool {
        encode((Job *)a);
    }
    return NULL;
}

// One frame: returns encode CPU ns summed over threads (including the commit on the main thread).
static uint64_t frame(Ctx *c, int variant, int f) {
    // Reuse of ring/allocator f % FLIGHT: wait for frame f - FLIGHT.
    if (c->serial >= FLIGHT &&
        ![c->ev waitUntilSignaledValue:c->serial - FLIGHT + 1 timeoutMS:5000]) {
        fprintf(stderr, "GPU timeout at frame %d (%s)\n", f, kNames[variant]);
        exit(1);
    }
    int T = g_threads < g_passes ? g_threads : g_passes;
    Job jobs[16];
    int per_pass = g_draws / g_passes;
    for (int t = 0; t < T; t++) {
        jobs[t].c = c;
        jobs[t].variant = variant;
        jobs[t].frame = (int)(c->serial % FLIGHT); // ring/allocator slot of this frame
        jobs[t].tidx = t;
        jobs[t].pass0 = g_passes * t / T;
        jobs[t].pass1 = g_passes * (t + 1) / T;
        jobs[t].draw0 = jobs[t].pass0 * per_pass;
        jobs[t].cpu_ns = 0;
    }
    uint64_t main0 = thread_ns();
    if (variant < V_MTL4) {
        for (int t = 0; t < T; t++) {
            jobs[t].cb = (variant == V_CLASSIC || variant == V_CLASSIC_TR) ? [c->q commandBuffer] : [c->q commandBufferWithUnretainedReferences];
            [jobs[t].cb enqueue]; // GPU order = submission order, whoever commits first
        }
    }
    uint64_t setup = thread_ns() - main0;
    if (T == 1) {
        encode(&jobs[0]);
    } else {
        pthread_t th[16];
        for (int t = 0; t < T; t++) pthread_create(&th[t], NULL, encode_thread, &jobs[t]);
        for (int t = 0; t < T; t++) pthread_join(th[t], NULL);
    }
    uint64_t c0 = thread_ns();
    c->serial++;
    if (variant < V_MTL4) {
        for (int t = 0; t < T; t++) {
            if (t == T - 1) [jobs[t].cb encodeSignalEvent:c->ev value:c->serial];
            [jobs[t].cb commit];
        }
    } else {
        id<MTL4CommandBuffer> list[16];
        for (int t = 0; t < T; t++) list[t] = c->cb4[t];
        [c->q4 commit:list count:(NSUInteger)T];
        [c->q4 signalEvent:c->ev value:c->serial];
    }
    uint64_t sum = setup + (thread_ns() - c0);
    for (int t = 0; t < T; t++) sum += jobs[t].cpu_ns;
    return sum;
}

static int cmp_u64(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return x < y ? -1 : x > y;
}

int main(int argc, const char **argv) {
    @autoreleasepool {
        int only = -1;
        for (int i = 1; i < argc; i++) {
            if (i + 1 >= argc) { fprintf(stderr, "missing value for %s\n", argv[i]); return 64; }
            const char *v = argv[++i];
            if (!strcmp(argv[i - 1], "--draws")) g_draws = atoi(v);
            else if (!strcmp(argv[i - 1], "--passes")) g_passes = atoi(v);
            else if (!strcmp(argv[i - 1], "--binds")) g_binds = atoi(v);
            else if (!strcmp(argv[i - 1], "--frames")) g_frames = atoi(v);
            else if (!strcmp(argv[i - 1], "--threads")) g_threads = atoi(v);
            else if (!strcmp(argv[i - 1], "--variant")) {
                for (int k = 0; k < V_COUNT; k++) if (!strcmp(v, kNames[k])) only = k;
                if (only < 0) { fprintf(stderr, "unknown variant %s\n", v); return 64; }
            } else { fprintf(stderr, "unknown option %s\n", argv[i - 1]); return 64; }
        }
        if (g_draws < 1 || g_draws > 100000 || g_passes < 1 || g_passes > g_draws || g_binds < 0 ||
            g_binds > 16 || g_frames < 2 || g_threads < 1 || g_threads > 16 || g_draws % g_passes) {
            fprintf(stderr, "bad parameters (draws 1..100000 divisible by passes, binds 0..16, threads 1..16)\n");
            return 64;
        }
        Ctx C = {0};
        Ctx *c = &C;
        c->dev = MTLCreateSystemDefaultDevice();
        if (!c->dev) return 3;
        BOOL m4 = [c->dev supportsFamily:MTLGPUFamilyMetal4];
        printf("device %s, Metal4 %s, draws %d passes %d binds %d frames %d threads %d\n",
               c->dev.name.UTF8String, m4 ? "yes" : "no", g_draws, g_passes, g_binds, g_frames, g_threads);
        NSError *err = nil;
        id<MTLLibrary> lib = [c->dev newLibraryWithSource:@(kSrc) options:nil error:&err];
        if (!lib) { fprintf(stderr, "MSL: %s\n", err.description.UTF8String); return 1; }
        MTLRenderPipelineDescriptor *pd = [MTLRenderPipelineDescriptor new];
        pd.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA8Unorm;
        pd.vertexFunction = [lib newFunctionWithName:@"vs"];
        pd.fragmentFunction = [lib newFunctionWithName:@"fs"];
        c->pso = [c->dev newRenderPipelineStateWithDescriptor:pd error:&err];
        pd.vertexFunction = [lib newFunctionWithName:@"vs_ab"];
        pd.fragmentFunction = [lib newFunctionWithName:@"fs_ab"];
        c->pso_ab = [c->dev newRenderPipelineStateWithDescriptor:pd error:&err];
        pd.vertexFunction = [lib newFunctionWithName:@"vs"];
        pd.fragmentFunction = [lib newFunctionWithName:@"fs_tr"];
        c->pso_tr = [c->dev newRenderPipelineStateWithDescriptor:pd error:&err];
        if (!c->pso || !c->pso_ab || !c->pso_tr) { fprintf(stderr, "pipeline: %s\n", err.description.UTF8String); return 1; }

        MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
        rd.initialCapacity = 64;
        c->rs = [c->dev newResidencySetWithDescriptor:rd error:&err];
        MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm
                                                                                     width:4 height:4 mipmapped:NO];
        td.storageMode = MTLStorageModeShared;
        for (int i = 0; i < POOL; i++) {
            c->bufs[i] = [c->dev newBufferWithLength:256 options:MTLResourceStorageModeShared];
            memset(c->bufs[i].contents, 0, 256);
            c->texs[i] = [c->dev newTextureWithDescriptor:td];
            [c->rs addAllocation:c->bufs[i]];
            [c->rs addAllocation:c->texs[i]];
        }
        MTLTextureDescriptor *rtd = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm
                                                                                      width:256 height:256 mipmapped:NO];
        rtd.usage = MTLTextureUsageRenderTarget;
        rtd.storageMode = MTLStorageModePrivate;
        c->rt = [c->dev newTextureWithDescriptor:rtd];
        [c->rs addAllocation:c->rt];
        for (int i = 0; i < FLIGHT; i++) {
            c->ring[i] = [c->dev newBufferWithLength:(NSUInteger)g_draws * REC options:MTLResourceStorageModeShared |
                                                                                         MTLResourceCPUCacheModeWriteCombined];
            [c->rs addAllocation:c->ring[i]];
        }
        [c->rs commit];
        [c->rs requestResidency];
        c->ev = [c->dev newSharedEvent];
        c->q = [c->dev newCommandQueue];
        [c->q addResidencySet:c->rs];
        int nv = V_COUNT;
        if (m4) {
            c->q4 = [c->dev newMTL4CommandQueue];
            [c->q4 addResidencySet:c->rs];
            MTL4ArgumentTableDescriptor *ad = [MTL4ArgumentTableDescriptor new];
            ad.maxBufferBindCount = 9;
            ad.maxTextureBindCount = 8;
            ad.maxSamplerStateBindCount = 0;
            for (int t = 0; t < g_threads; t++) {
                c->table[t] = [c->dev newArgumentTableWithDescriptor:ad error:&err];
                if (!c->table[t]) { fprintf(stderr, "argument table: %s\n", err.description.UTF8String); return 1; }
                c->cb4[t] = [c->dev newCommandBuffer];
                for (int f = 0; f < FLIGHT; f++) c->alloc[f][t] = [c->dev newCommandAllocator];
            }
        } else {
            nv = V_MTL4; // classic variants only
        }
        if (only >= nv) { fprintf(stderr, "Metal 4 unavailable\n"); return 2; }

        // Rounds: every variant runs F frames per round, rounds interleave variants (load drift hits all).
        const int rounds = 5;
        uint64_t *cpu = calloc((size_t)V_COUNT * rounds * g_frames, sizeof(uint64_t));
        uint64_t wall[V_COUNT][5] = {{0}};
        for (int r = 0; r < rounds; r++) {
            for (int v = 0; v < nv; v++) {
                if (only >= 0 && v != only) continue;
                @autoreleasepool {
                    for (int f = 0; f < 3; f++) frame(c, v, f); // warm-up
                    uint64_t w0 = now_ns();
                    for (int f = 0; f < g_frames; f++) cpu[((size_t)v * rounds + r) * g_frames + f] = frame(c, v, f);
                    [c->ev waitUntilSignaledValue:c->serial timeoutMS:10000];
                    wall[v][r] = now_ns() - w0;
                }
            }
        }
        if (![c->ev waitUntilSignaledValue:c->serial timeoutMS:10000]) { fprintf(stderr, "GPU did not finish\n"); return 1; }
        printf("%-12s %12s %12s %12s %14s\n", "variant", "cpu us/draw", "p10", "p90", "wall us/frame");
        for (int v = 0; v < nv; v++) {
            if (only >= 0 && v != only) continue;
            size_t n = (size_t)rounds * g_frames;
            uint64_t *s = cpu + (size_t)v * n;
            qsort(s, n, sizeof(uint64_t), cmp_u64);
            uint64_t ws[5];
            memcpy(ws, wall[v], sizeof ws);
            qsort(ws, 5, sizeof(uint64_t), cmp_u64);
            printf("%-12s %12.3f %12.3f %12.3f %14.1f\n", kNames[v], s[n / 2] / 1000.0 / g_draws,
                   s[n / 10] / 1000.0 / g_draws, s[n * 9 / 10] / 1000.0 / g_draws, ws[2] / 1000.0 / g_frames);
        }
        printf("done\n");
        free(cpu);
    }
    return 0;
}
