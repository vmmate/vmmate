#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Tests winemagic's composition order (occlude.h) without Wine, on stand-in window trees: Steam's
# two sibling CEF browsers (the store view above the full-window SteamUI, each with nested
# children), a big window above a smaller sibling below it (the small one must not cut a hole into
# the big one), descendants over ancestors, and unknown orders (too deep) answering "not above".
# Usage: engine/winemagic/test-occlude.sh   (a check.sh gate; needs only clang)
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
cat > "$T/t.c" <<'EOF'
#include <stdio.h>
#include "occlude.h"
/* window w: parent[w], and prev[w] = the sibling just above it (0: topmost) */
static occlude_hwnd par[64], prv[64];
static occlude_hwnd p( occlude_hwnd w ) { return w < 64 ? par[w] : 0; }
static occlude_hwnd v( occlude_hwnd w ) { return w < 64 ? prv[w] : 0; }
static int fails;
static void ok( int got, int want, const char *what )
{
    printf( "%s %s\n", got == want ? "ok  " : "FAIL", what );
    fails += got != want;
}
int main( void )
{
    /* top-level 1 (desktop 0). Children in z-order, top first: 2 (store CefBrowserWindow) then
       3 (SteamUI CefBrowserWindow). 4 = Chrome_WidgetWin_1 in 2, 5 = its legacy child; 6 in 3, 7 in 6. */
    par[2] = par[3] = 1; prv[3] = 2;
    par[4] = 2; par[5] = 4; par[6] = 3; par[7] = 6;
    ok( occlude_above( 5, 7, p, v ), 1, "store view's presenter is above the SteamUI's (nested siblings)" );
    ok( occlude_above( 7, 5, p, v ), 0, "the SteamUI's presenter is not above the store view's" );
    ok( occlude_above( 4, 6, p, v ), 1, "store Chrome_WidgetWin_1 above the SteamUI one" );
    /* a big window 8 above a smaller sibling 9 below it (both children of 1, after 3) */
    par[8] = par[9] = 1; prv[8] = 3; prv[9] = 8;
    ok( occlude_above( 9, 8, p, v ), 0, "a smaller sibling below a big one cuts no hole into it" );
    ok( occlude_above( 8, 9, p, v ), 1, "the big sibling above covers the smaller one below" );
    ok( occlude_above( 2, 9, p, v ), 1, "the topmost sibling is above the bottom one" );
    /* descendants over ancestors, whatever their sizes */
    ok( occlude_above( 5, 2, p, v ), 1, "a descendant is above its ancestor" );
    ok( occlude_above( 2, 5, p, v ), 0, "an ancestor is never above its descendant" );
    ok( occlude_above( 1, 7, p, v ), 0, "the top-level window is below every child" );
    ok( occlude_above( 7, 1, p, v ), 1, "a child presenter is above the top-level window" );
    ok( occlude_above( 5, 5, p, v ) || occlude_above( 0, 5, p, v ), 0, "itself or no window: not above" );
    /* different top-level windows (no common ancestor below the desktop: a common ancestor 0 is never
       found since the chains stop before it) */
    par[10] = 0; par[11] = 10;
    ok( occlude_above( 11, 5, p, v ), 0, "a window of another top-level window: not above" );
    /* deeper than OCCLUDE_DEPTH: unknown, so not above */
    for (int i = 20; i < 60; i++) par[i] = i - 1;
    par[19] = 1; prv[19] = 9;
    ok( occlude_above( 59, 9, p, v ), 0, "a chain deeper than OCCLUDE_DEPTH answers not above" );
    printf( "occlude: %s\n", fails ? "FAIL" : "PASS" );
    return fails != 0;
}
EOF
/usr/bin/clang -arch "$(uname -m)" -Wall -Werror -O1 -I"$HERE" -o "$T/t" "$T/t.c"
"$T/t"
