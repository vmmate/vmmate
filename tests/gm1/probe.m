// GM1 identity probe (docs/designs/gm1-game-mode.md): a borderless window covering the main
// screen, put into a native fullscreen Space; prints the main bundle CoreFoundation sees, then
// stays up for PROBE_SECS seconds so the caller can read gamepolicyctl. Lab use only.
#import <AppKit/AppKit.h>

int main(int argc, char **argv)
{
    @autoreleasepool
    {
        double secs = argc > 1 ? atof(argv[1]) : 8;
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        NSRect r = [[NSScreen mainScreen] frame];
        NSWindow *w = [[NSWindow alloc] initWithContentRect:r styleMask:NSWindowStyleMaskBorderless
                                                    backing:NSBackingStoreBuffered defer:NO];
        [w setBackgroundColor:[NSColor blackColor]];
        [w setCollectionBehavior:NSWindowCollectionBehaviorFullScreenPrimary];
        [w makeKeyAndOrderFront:nil];
        [app activateIgnoringOtherApps:YES];
        NSBundle *b = [NSBundle mainBundle];
        printf("probe: pid=%d bundle=%s id=%s category=%s\n", getpid(), [[b bundlePath] UTF8String],
               [[b bundleIdentifier] UTF8String] ?: "none",
               [[[b infoDictionary] objectForKey:@"LSApplicationCategoryType"] UTF8String] ?: "none");
        fflush(stdout);
        [w performSelector:@selector(toggleFullScreen:) withObject:nil afterDelay:0.5];
        [app performSelector:@selector(terminate:) withObject:nil afterDelay:secs];
        [app run];
    }
    return 0;
}
