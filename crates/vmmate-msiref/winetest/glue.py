#!/usr/bin/env python3
"""Apply the vmmate-msiref glue to an msi files.c (CrossOver 26.3 or WineHQ 9.0+). Usage: glue.py <files.c>

The same edit as engine/patches/0268-msi-removefiles-keep-through-vmmate-msiref.patch, by text, so it applies
to Wine 9.0 for the Linux probe (build.sh). Already glued: exits 0 and changes nothing.
"""
import sys

p = sys.argv[1]
s = open(p).read()
if "vmm_msiref_keep" in s:
    sys.exit(0)


def sub(old, new):
    global s
    assert s.count(old) == 1, (old, s.count(old))
    s = s.replace(old, new)


GLUE = r'''/* vmmate (engine patch): Windows keeps a file another installed product still uses: its SharedDLLs
 * count stays above zero, or the product's component at the same key path still has a client. Wine
 * computes the count (refcount_component) but never reads it here, so an older Visual C++ redist's
 * major-upgrade removal deleted the vcruntime140.dll a newer one had just written (The Alters). That
 * rule is vmmate-msiref (crates/vmmate-msiref, Rust), asked only for a file Wine is about to delete
 * and only with VMMATE_MSIREF=1. Without the switch or the module: deleted, as before. */
static UINT (CDECL *vmm_msiref)(const WCHAR *, const WCHAR *, const WCHAR *);

static BOOL WINAPI vmm_msiref_init(INIT_ONCE *once, void *param, void **context)
{
    WCHAR value[8];
    DWORD len = GetEnvironmentVariableW(L"VMMATE_MSIREF", value, ARRAY_SIZE(value));
    unsigned int (CDECL *version)(void);
    HMODULE module;

    if (len != 1 || value[0] != '1') return TRUE;
    if (!(module = LoadLibraryExW(L"vmmate_msiref.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32))) return TRUE;
    version = (void *)GetProcAddress(module, "vmmate_msiref_version");
    if (version && version() == 1)
        vmm_msiref = (void *)GetProcAddress(module, "vmmate_msiref_keep");
    if (!vmm_msiref) FreeLibrary(module);
    return TRUE;
}

static BOOL vmm_msiref_keep( MSIPACKAGE *package, MSIFILE *file )
{
    static INIT_ONCE once = INIT_ONCE_STATIC_INIT;
    UINT reason;

    InitOnceExecuteOnce( &once, vmm_msiref_init, NULL, NULL );
    if (!vmm_msiref) return FALSE;
    msi_disable_fs_redirection( package );
    reason = vmm_msiref( file->TargetPath, file->Version, package->ProductCode );
    msi_revert_fs_redirection( package );
    if (reason) WARN( "vmmate msiref: keeping %s (reason %u)\n", debugstr_w(file->TargetPath), reason );
    return reason != 0;
}

UINT ACTION_RemoveFiles( MSIPACKAGE *package )
'''

sub("UINT ACTION_RemoveFiles( MSIPACKAGE *package )\n", GLUE)
sub('''        if (file->state == msifs_installed)
            WARN("removing installed file %s\\n", debugstr_w(file->TargetPath));
''', '''        if (vmm_msiref_keep( package, file ))
            continue;

        if (file->state == msifs_installed)
            WARN("removing installed file %s\\n", debugstr_w(file->TargetPath));
''')
open(p, "w").write(s)
