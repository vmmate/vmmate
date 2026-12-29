# Wine test shaders (test input only)

The `.dxbc` files here are fxc output embedded as DWORD arrays in Wine 9.0's
`dlls/d3dcompiler_43/tests/blob.c` and `reflection.c` (LGPL-2.1-or-later test data), extracted by
`../../tools/extract-dxbc.py`. They are read only by this crate's tests (include_bytes!), never
linked into a shipped module. The expected answers in the tests are Windows' answers as those
Wine tests state them (`ok()` lines outside `todo_wine`).
