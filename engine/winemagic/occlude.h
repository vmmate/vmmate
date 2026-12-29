/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* winemagic: which of two windows of one top-level window is composed on top, the way DWM orders
   swap-chain windows. Pure logic over a window tree given by two
   callbacks, so engine/winemagic/test-occlude.sh tests it without Wine; glue.c passes win32u's
   NtUserGetAncestor(GA_PARENT) and NtUserGetWindowRelative(GW_HWNDPREV).

   c is above h when c is a descendant of h, or when, below their closest common ancestor, the
   ancestor (or self) of c comes before the one of h in z-order (Windows lists the topmost sibling
   first, so walking GW_HWNDPREV from h's side reaches c's side). An ancestor of h is never above
   h (a child is composed over its parent), whatever its size or clip styles. Unknown
   orders (chains deeper than OCCLUDE_DEPTH, a sibling walk longer than OCCLUDE_SIBLINGS, no
   common ancestor) answer 0: the window is then presented whole, as before the fix. */
#ifndef WINEMAGIC_OCCLUDE_H
#define WINEMAGIC_OCCLUDE_H

#include <stdint.h>

#define OCCLUDE_DEPTH 32
#define OCCLUDE_SIBLINGS 1024

typedef uintptr_t occlude_hwnd;
/* the parent of w (0 at the top: the desktop or no parent) */
typedef occlude_hwnd (*occlude_parent_fn)( occlude_hwnd w );
/* the sibling just above w in z-order (0 when w is the topmost) */
typedef occlude_hwnd (*occlude_prev_fn)( occlude_hwnd w );

/* w and its ancestors, w first; the count, or 0 when deeper than OCCLUDE_DEPTH */
static inline unsigned int occlude_chain( occlude_hwnd w, occlude_parent_fn parent, occlude_hwnd *out )
{
    unsigned int n = 0;
    while (w)
    {
        if (n == OCCLUDE_DEPTH) return 0;
        out[n++] = w;
        w = parent( w );
    }
    return n;
}

/* 1 when c is composed above h (see the top of this file), else 0 */
static inline int occlude_above( occlude_hwnd c, occlude_hwnd h, occlude_parent_fn parent, occlude_prev_fn prev )
{
    occlude_hwnd cc[OCCLUDE_DEPTH], hc[OCCLUDE_DEPTH], w;
    unsigned int nc, nh, i, j, k;

    if (!c || !h || c == h) return 0;
    if (!(nc = occlude_chain( c, parent, cc )) || !(nh = occlude_chain( h, parent, hc ))) return 0;
    for (i = 1; i < nc; i++) if (cc[i] == h) return 1;  /* c is a descendant of h */
    for (j = 1; j < nh; j++) if (hc[j] == c) return 0;  /* c is an ancestor of h */
    /* the closest common ancestor: the first of c's ancestors that is also one of h's */
    for (i = 1; i < nc; i++)
        for (j = 1; j < nh; j++)
            if (cc[i] == hc[j])
            {
                /* cc[i - 1] and hc[j - 1] are siblings under it: is c's one above h's one? */
                for (w = prev( hc[j - 1] ), k = 0; w && k < OCCLUDE_SIBLINGS; w = prev( w ), k++)
                    if (w == cc[i - 1]) return 1;
                return 0;
            }
    return 0;
}

#endif
