#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-2.1-or-later
# Tests the visible rect rule of win32u's get_visible_rect without Wine: the header vmm_visible.h, taken
# out of the engine patch that adds it, so the tested text is the one the engine compiles. A window whose
# caption the Mac draws keeps the cut its style asks for; a program that draws its own title area
# (Firefox, Chrome, VSCodium, SumatraPDF) keeps all of its client area. At 96, 144 and 192 dpi.
# Usage: engine/winemagic/test-visible.sh   (a check.sh gate; needs only clang)
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
P=("$HERE"/../patches/*-win32u-visible-rect-keeps-a-client-area-in-the-title-area.patch)
[ "${#P[@]}" = 1 ] && [ -f "${P[0]}" ] || { echo "test-visible: the engine patch with vmm_visible.h is missing"; exit 1; }
awk '/^diff /{f=0} f && /^\+/{print substr($0,2)} /^\+\+\+ b\/dlls\/win32u\/vmm_visible\.h/{f=1}' "${P[0]}" > "$T/vmm_visible.h"
grep -q '^+    vmm_visible_keep_client( &rects->window, &rects->client, &visible_rect );' "${P[0]}" ||
  { echo "test-visible: get_visible_rect does not call vmm_visible_keep_client"; exit 1; }
grep -q '^+    dpi = vmm_visible_dpi( dpi, get_system_dpi(),' "${P[0]}" ||
  { echo "test-visible: get_visible_rect does not take the caption's dpi"; exit 1; }
cat > "$T/t.c" <<'EOF'
#include <stdio.h>
typedef struct { int left, top, right, bottom; } RECT;
#include "vmm_visible.h"
static int fails;
/* borders l, t, r, b inside the window: the client's, the style's cut, the wanted visible rect's */
static void ok( const char *what, int dpi, const int c[4], const int s[4], const int v[4] )
{
    RECT w = { -20, 40, 1480, 1040 };
    RECT client = { w.left + c[0], w.top + c[1], w.right - c[2], w.bottom - c[3] };
    RECT vis = { w.left + s[0], w.top + s[1], w.right - s[2], w.bottom - s[3] };
    int got = 0;
    vmm_visible_keep_client( &w, &client, &vis );
    got = vis.left == w.left + v[0] && vis.top == w.top + v[1] && vis.right == w.right - v[2] && vis.bottom == w.bottom - v[3];
    printf( "%s %d dpi: %s\n", got ? "ok  " : "FAIL", dpi, what );
    fails += !got;
}
#define R(a, b, c, d) (const int[4]){ a, b, c, d }
int main( void )
{
    /* dpi, sizing frame, dialog frame, caption, small caption, menu */
    static const int m[3][6] = { { 96, 4, 3, 26, 19, 19 }, { 144, 5, 3, 38, 27, 28 }, { 192, 5, 3, 56, 40, 38 } };
    int i;
    for (i = 0; i < 3; i++)
    {
        const int d = m[i][0], f = m[i][1], g = m[i][2], c = m[i][3], t = m[i][4], u = m[i][5];
        ok( "normal window", d, R(f, c, f, f), R(f, c, f, f), R(f, c, f, f) );
        ok( "normal window with a menu and a scroll bar", d, R(f, c + u, f + 17, f), R(f, c, f, f), R(f, c, f, f) );
        ok( "dialog", d, R(g, c, g, g), R(g, c, g, g), R(g, c, g, g) );
        ok( "tool window", d, R(g, t, g, g), R(g, t, g, g), R(g, t, g, g) );
        ok( "layered window (nothing cut)", d, R(f, c, f, f), R(0, 0, 0, 0), R(0, 0, 0, 0) );
        ok( "client area is the whole window", d, R(0, 0, 0, 0), R(f, c, f, f), R(0, 0, 0, 0) );
        ok( "own title area (Chrome, Firefox)", d, R(f, 0, f, f), R(f, c, f, f), R(f, 0, f, f) );
        ok( "own title area, one pixel kept on top", d, R(f, 1, f, f), R(f, c, f, f), R(f, 1, f, f) );
        ok( "own title area, maximized", d, R(f, f, f, f), R(f, c, f, f), R(f, f, f, f) );
        ok( "caption of 96 dpi, cut of 192 dpi (KeePassXC, PuTTY)", d, R(4, 30, 4, 4), R(5, 56, 5, 5), R(4, 30, 4, 4) );
        ok( "client area past the window", d, R(-9, -9, -9, -9), R(f, c, f, f), R(0, 0, 0, 0) );
        ok( "no client area", d, R(700, 500, 800, 500), R(f, c, f, f), R(f, c, f, f) );
    }
    {
        /* a classic menu bar below a caption of 96 dpi on a 192 dpi screen: [cut at 96, at 192] */
        static const int cut[2][4] = { { 4, 30, 4, 4 }, { 5, 56, 5, 5 } };
        const int *s = cut[vmm_visible_dpi( 192, 96, 1 ) == 192];
        ok( "menu bar below a caption of 96 dpi", 192, R(4, 49, 4, 4), s, R(4, 30, 4, 4) );
        s = cut[vmm_visible_dpi( 192, 192, 0 ) == 192];
        ok( "menu bar below a caption of 192 dpi", 192, R(5, 94, 5, 5), s, R(5, 56, 5, 5) );
        fails += vmm_visible_dpi( 96, 192, 0 ) != 96;  /* dpi unaware */
    }
    printf( "visible: %s\n", fails ? "FAIL" : "PASS" );
    return fails != 0;
}
EOF
/usr/bin/clang -arch "$(uname -m)" -Wall -Werror -O1 -I"$T" -o "$T/t" "$T/t.c"
"$T/t"
