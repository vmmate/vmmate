// gpu-pass-times-probe: the day-1 Mac kill check of VMMATE_GPU_PASS_TIMES (docs/designs/gpu-pass-times.md).
// Does this Mac write stage-boundary timestamps into a classic MTLCounterSampleBuffer, the only sampling
// the executor's classic command buffers can use? wgpu #9414 reports zeros on macOS 26 for an EMPTY
// compute pass; Apple DTS (forum thread 835743) says an encoder with no GPU work writes no timestamp even
// with MTL4 counter heaps. So each case runs once with real work and once empty.
//
//   clang -fobjc-arc -O1 -framework Metal -framework Foundation scripts/gpu-pass-times-probe.m -o /tmp/pt-probe
//   /tmp/pt-probe     one line per case and a VERDICT line; exit 0 when the working render and compute
//                     cases both wrote non-zero, ordered timestamps
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdio.h>
#include <string.h>

static const char *KERNEL =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "kernel void k(device uint *o [[buffer(0)]], uint i [[thread_position_in_grid]]) {\n"
    "  uint v = i; for (uint n = 0; n < 256; n++) v = v * 1664525u + 1013904223u; o[i] = v; }\n"
    "struct V { float4 p [[position]]; };\n"
    "vertex V vs(uint id [[vertex_id]]) { V o; float2 t = float2((id << 1) & 2, id & 2);\n"
    "  o.p = float4(t * 2.0 - 1.0, 0, 1); return o; }\n"
    "fragment float4 fs(V in [[stage_in]]) { float a = in.p.x;\n"
    "  for (int n = 0; n < 64; n++) a = fract(a * 1.37 + 0.11); return float4(a); }\n";

static int report(const char *name, const uint64_t *t, int n) {
    int ok = 1;
    printf("%-20s", name);
    for (int i = 0; i < n; i++) {
        printf(" %llu", (unsigned long long)t[i]);
        if (t[i] == 0 || t[i] == MTLCounterErrorValue) ok = 0;
    }
    // render: vertex start <= vertex end, fragment start <= fragment end
    for (int i = 1; i < n && ok; i += 2)
        if (t[i] < t[i - 1]) ok = 0;
    if (ok) printf("  span=%llu", (unsigned long long)(t[n - 1] - t[0]));
    printf("  %s\n", ok ? "OK" : "ZERO-OR-ERROR");
    return ok;
}

int main(void) {
    @autoreleasepool {
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        if (!dev) { printf("no Metal device\n"); return 3; }
        NSOperatingSystemVersion v = [[NSProcessInfo processInfo] operatingSystemVersion];
        printf("device %s macOS %ld.%ld stage=%d draw=%d dispatch=%d blit=%d\n", dev.name.UTF8String,
               (long)v.majorVersion, (long)v.minorVersion,
               [dev supportsCounterSampling:MTLCounterSamplingPointAtStageBoundary],
               [dev supportsCounterSampling:MTLCounterSamplingPointAtDrawBoundary],
               [dev supportsCounterSampling:MTLCounterSamplingPointAtDispatchBoundary],
               [dev supportsCounterSampling:MTLCounterSamplingPointAtBlitBoundary]);
        id<MTLCounterSet> ts = nil;
        for (id<MTLCounterSet> s in dev.counterSets)
            if ([s.name isEqualToString:MTLCommonCounterSetTimestamp]) ts = s;
        if (!ts) { printf("no timestamp counter set\nVERDICT classic=dead\n"); return 1; }
        NSError *err = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:@(KERNEL) options:nil error:&err];
        if (!lib) { printf("compile: %s\n", err.description.UTF8String); return 4; }
        id<MTLComputePipelineState> cp =
            [dev newComputePipelineStateWithFunction:[lib newFunctionWithName:@"k"] error:&err];
        MTLRenderPipelineDescriptor *rd = [MTLRenderPipelineDescriptor new];
        rd.vertexFunction = [lib newFunctionWithName:@"vs"];
        rd.fragmentFunction = [lib newFunctionWithName:@"fs"];
        rd.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA8Unorm;
        id<MTLRenderPipelineState> rp = [dev newRenderPipelineStateWithDescriptor:rd error:&err];
        if (!cp || !rp) { printf("pipelines: %s\n", err.description.UTF8String); return 4; }
        MTLTextureDescriptor *td =
            [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm
                                                               width:2048 height:2048 mipmapped:NO];
        td.usage = MTLTextureUsageRenderTarget;
        td.storageMode = MTLStorageModePrivate;
        id<MTLTexture> rt = [dev newTextureWithDescriptor:td];
        id<MTLBuffer> buf = [dev newBufferWithLength:1 << 22 options:MTLResourceStorageModePrivate];
        id<MTLCommandQueue> q = [dev newCommandQueue];
        int render_ok = 0, compute_ok = 0;
        for (int empty = 0; empty < 2; empty++) {
            MTLCounterSampleBufferDescriptor *sd = [MTLCounterSampleBufferDescriptor new];
            sd.counterSet = ts;
            sd.sampleCount = 16;
            sd.storageMode = MTLStorageModeShared;
            id<MTLCounterSampleBuffer> sb = [dev newCounterSampleBufferWithDescriptor:sd error:&err];
            if (!sb) { printf("sample buffer: %s\n", err.description.UTF8String); return 5; }
            id<MTLCommandBuffer> cb = [q commandBuffer];
            MTLRenderPassDescriptor *pd = [MTLRenderPassDescriptor renderPassDescriptor];
            pd.colorAttachments[0].texture = rt;
            pd.colorAttachments[0].loadAction = MTLLoadActionClear;
            pd.colorAttachments[0].storeAction = MTLStoreActionStore;
            MTLRenderPassSampleBufferAttachmentDescriptor *ra = pd.sampleBufferAttachments[0];
            ra.sampleBuffer = sb;
            ra.startOfVertexSampleIndex = 0;
            ra.endOfVertexSampleIndex = 1;
            ra.startOfFragmentSampleIndex = 2;
            ra.endOfFragmentSampleIndex = 3;
            id<MTLRenderCommandEncoder> re = [cb renderCommandEncoderWithDescriptor:pd];
            if (!empty) {
                [re setRenderPipelineState:rp];
                [re drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            }
            [re endEncoding];
            MTLComputePassDescriptor *cd = [MTLComputePassDescriptor computePassDescriptor];
            cd.sampleBufferAttachments[0].sampleBuffer = sb;
            cd.sampleBufferAttachments[0].startOfEncoderSampleIndex = 4;
            cd.sampleBufferAttachments[0].endOfEncoderSampleIndex = 5;
            id<MTLComputeCommandEncoder> ce = [cb computeCommandEncoderWithDescriptor:cd];
            if (!empty) {
                [ce setComputePipelineState:cp];
                [ce setBuffer:buf offset:0 atIndex:0];
                [ce dispatchThreads:MTLSizeMake(1 << 20, 1, 1) threadsPerThreadgroup:MTLSizeMake(256, 1, 1)];
            }
            [ce endEncoding];
            MTLBlitPassDescriptor *bd = [MTLBlitPassDescriptor blitPassDescriptor];
            bd.sampleBufferAttachments[0].sampleBuffer = sb;
            bd.sampleBufferAttachments[0].startOfEncoderSampleIndex = 6;
            bd.sampleBufferAttachments[0].endOfEncoderSampleIndex = 7;
            id<MTLBlitCommandEncoder> be = [cb blitCommandEncoderWithDescriptor:bd];
            if (!empty) [be fillBuffer:buf range:NSMakeRange(0, 1 << 22) value:7];
            [be endEncoding];
            [cb commit];
            [cb waitUntilCompleted];
            uint64_t t[8] = {0};
            NSData *d = [sb resolveCounterRange:NSMakeRange(0, 8)];
            if (d) memcpy(t, d.bytes, MIN(d.length, sizeof t));
            printf("-- %s encoders, command buffer GPU time %.3f ms\n", empty ? "empty" : "working",
                   (cb.GPUEndTime - cb.GPUStartTime) * 1e3);
            int r = report("classic render v/f", t, 4);
            int k = report("classic compute", t + 4, 2);
            report("classic blit", t + 6, 2);
            if (!empty) { render_ok = r; compute_ok = k; }
        }
        MTLTimestamp c0, g0, c1, g1;
        [dev sampleTimestamps:&c0 gpuTimestamp:&g0];
        [NSThread sleepForTimeInterval:0.05];
        [dev sampleTimestamps:&c1 gpuTimestamp:&g1];
        printf("calibration cpu %llu gpu %llu ratio %.6f\n", (unsigned long long)(c1 - c0),
               (unsigned long long)(g1 - g0), g1 > g0 ? (double)(c1 - c0) / (double)(g1 - g0) : 0.0);
        printf("VERDICT classic=%s\n", render_ok && compute_ok ? "works" : "dead");
        return render_ok && compute_ok ? 0 : 1;
    }
}
