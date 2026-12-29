Tessellation test bytecode (fxc output) copied from Wine's own d3d11 test source,
dlls/d3d11/tests/d3d11.c (LGPL-2.1-or-later; we took the file from the CrossOver 26.3 source
drop, which carries Wine's tests unchanged): test_quad_tessellation
(hs_quad_ccw / hs_quad_cw / ds_quad: no control-point phase, six fork phases),
test_clip_distance (clip_vs / clip_hs / clip_ds: a control-point phase),
draw_quad_vs_ default_vs_code (vs_default) and draw_color_quad_ ps_color_code (ps_color).
Test data only (never linked into a binary); licence and provenance in NOTICE.
