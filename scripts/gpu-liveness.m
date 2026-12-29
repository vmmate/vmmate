// gpu-liveness: the host GPU path is alive (scripts/gpu-health.py runs it in a child with a deadline).
//   gpu-liveness ws     one WindowServer round trip (main display id and its current mode)
//   gpu-liveness metal  an empty Metal command buffer on the default device, committed and waited for
// Exit 0 when the step finished. A step that never returns is the signal: on 2026-10-17 a test process
// held the AGX submit lock while exiting, "IOGPU Completion" and every Metal client (WindowServer, then
// the userspace watchdog: kernel panic after 120 s) waited behind it. The caller never kills this
// helper (a process stuck in a GPU wait must not be killed): it reports the host as blocked instead.
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <string.h>

int main(int argc, const char **argv) {
    @autoreleasepool {
        if (argc > 1 && strcmp(argv[1], "ws") == 0) {
            CGDirectDisplayID d = CGMainDisplayID();
            CGDisplayModeRef m = CGDisplayCopyDisplayMode(d);
            if (m) CGDisplayModeRelease(m);
            return 0;
        }
        if (argc > 1 && strcmp(argv[1], "metal") == 0) {
            id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
            if (!dev) return 3;
            id<MTLCommandQueue> q = [dev newCommandQueue];
            id<MTLCommandBuffer> cb = [q commandBuffer];
            [cb commit];
            [cb waitUntilCompleted];
            return cb.status == MTLCommandBufferStatusCompleted ? 0 : 4;
        }
        fprintf(stderr, "usage: gpu-liveness ws|metal\n");
        return 2;
    }
}
