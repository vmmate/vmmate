/* K7e (docs/designs/k7e-two-stage-loader.md): a 64-bit program linked at 0x100000000 without
 * relocations, as 64-bit Free Pascal / Lazarus programs are (PeaZip 11.4). It starts only where the
 * process can map its preferred base. Built by scripts/engine-probes.py (lowimage.exe for the engine's
 * own 64-bit side, lowimagex64.exe emulated) with --image-base 0x100000000 and no base relocations.
 * Prints the base it runs at; exit 0 when that is 0x100000000, 2 otherwise (it cannot be: the loader
 * refuses to relocate an image without relocations, c0000018). */
#include <windows.h>
#include <stdio.h>

int main(void)
{
    HMODULE self = GetModuleHandleW(NULL);
    MEMORY_BASIC_INFORMATION mbi;
    void *probe = (void *)0x100800000; /* just above the image: the 4-8 GB reserve is Windows space */
    SIZE_T got = VirtualQuery(probe, &mbi, sizeof(mbi));

    printf("base %p; 0x100800000 %s\n", (void *)self,
           got ? (mbi.State == MEM_FREE ? "free" : mbi.State == MEM_RESERVE ? "reserved" : "committed") : "unknown");
    return self == (HMODULE)0x100000000 ? 0 : 2;
}
