/*
 * vmmate-gdi's Wine oracle (tests only): the few win32u symbols that Wine's
 * dlls/win32u/dibdrv/primitives.c needs besides itself. build.rs compiles primitives.c unchanged
 * from the reference source tree (read-only) and this file, whose get_default_color_table and
 * get_rop_codes are extracted verbatim from dib.c and objects.c into extracted.c by build.rs.
 * Nothing here runs Wine; the archive is linked into the integration tests only.
 */
#include "ntgdi_private.h"
#include "dibdrv/dibdrv.h"
#include "wine/debug.h"

int __wine_dbg_header( enum __wine_debug_class cls, struct __wine_debug_channel *channel,
                       const char *function )
{
    return -1;
}

int __wine_dbg_output( const char *str )
{
    return 0;
}

#include "extracted.c"

/* layout probes: the Rust mirrors in src/types.rs must agree */
int oracle_layout( int which )
{
    switch (which)
    {
    case 0: return sizeof(dib_info);
    case 1: return offsetof(dib_info, bits);
    case 2: return offsetof(dib_info, red_mask);
    case 3: return offsetof(dib_info, color_table);
    case 4: return offsetof(dib_info, funcs);
    case 5: return sizeof(primitive_funcs);
    case 6: return sizeof(struct bitblt_coords);
    case 7: return sizeof(struct line_params);
    case 8: return sizeof(struct stretch_params);
    case 9: return sizeof(struct intensity_range);
    case 10: return sizeof(struct font_gamma_ramp);
    case 11: return sizeof(TRIVERTEX);
    case 12: return sizeof(BLENDFUNCTION);
    case 13: return offsetof(primitive_funcs, halftone);
    }
    return -1;
}
